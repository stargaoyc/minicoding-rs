//! 纯函数 Provider 请求标准化转换管道（`ProviderTransform`，RFC-0003 Stage 6）。
//!
//! 吸收不同 `OpenAI` 兼容网关（`OpenAI` 官方 / `DeepSeek` / `OpenRouter` / `LiteLLM` / Ollama / vLLM）
//! 的协议细节差异，避免各 Provider 主文件膨胀：
//! - [`sanitize_tool_call_ids`]：将任意 `call_id` 规范化为安全 ASCII 字母/数字/`_`/`-` 字符集并限定最大长度
//!   （默认 40 字节，兼容主流兼容网关最严约束），通过映射表与防碰撞去重集合保证 `assistant.tool_calls`
//!   与 `Role::Tool` 结果的配对 ID 同步重写且永不因非法字符替换产生冲突；
//! - [`coalesce_adjacent_roles`]：合并相邻同角色非工具消息，满足严格交替对话约束；
//! - [`strip_unsupported_reasoning_params`]：对推理模型剥离不支持的采样与停止参数；
//! - [`apply_request_transforms`]：按确定顺序组合上述纯函数转换。

use minicoding_core::model::{ContentBlock, Message, Role};
use minicoding_core::provider::{ChatRequest, GenerationParams};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

/// 请求标准化配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransformConfig {
    /// `tool_call_id` 最大长度上限（0 表示不截断；默认 40 字节兼容 `OpenAI` 及兼容网关约束）。
    pub max_tool_call_id_len: usize,
    /// 是否合并相邻的同角色纯文本/内容消息（兼容要求严格角色交替的上游网关）。
    pub coalesce_same_role: bool,
    /// 是否为推理模型剥离 `temperature` / `top_p` / `stop` / `seed`。
    pub strip_reasoning_sampling: bool,
    /// 是否剥离历史中的 `ContentBlock::Thinking`（防止向不支持回传思考块的端点发送时报错）。
    pub strip_thinking_blocks: bool,
}

impl Default for TransformConfig {
    fn default() -> Self {
        Self {
            max_tool_call_id_len: 40,
            coalesce_same_role: false,
            strip_reasoning_sampling: true,
            strip_thinking_blocks: true,
        }
    }
}

/// 判断给定模型名是否为不支持自定义采样参数的推理模型。
#[must_use]
pub fn is_reasoning_model_name(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    let base = m.rsplit('/').next().unwrap_or(&m);
    base.starts_with("o1")
        || base.starts_with("o3")
        || base.starts_with("o4")
        || base.starts_with("o5")
        || base.starts_with("gpt-5")
        || base.starts_with("deepseek-r")
}

/// 将单个 `tool_call_id` 清洗为 ASCII 字母/数字/`_`/`-` 并在超长时以稳定 FNV-1a 哈希后缀压缩。
#[must_use]
pub fn sanitize_single_tool_call_id(raw: &str, max_len: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let base = if cleaned.is_empty() {
        "call_0".to_string()
    } else {
        cleaned
    };
    if max_len == 0 || base.len() <= max_len {
        return base;
    }
    let hash = fnv1a_64(raw.as_bytes());
    let mut suffix = String::with_capacity(9);
    let _ = write!(suffix, "_{hash:08x}");
    let keep = max_len.saturating_sub(suffix.len());
    let prefix: String = base.chars().take(keep).collect();
    format!("{prefix}{suffix}")
}

fn fnv1a_64(bytes: &[u8]) -> u32 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    #[allow(clippy::cast_possible_truncation)]
    {
        (h ^ (h >> 32)) as u32
    }
}

/// 构造防碰撞的稳定后缀 ID（在 `max_len` 约束下附加 FNV-1a 哈希与可选序号）。
fn disambiguate_sanitized_id(base: &str, raw: &str, max_len: usize, attempt: u32) -> String {
    let mut hash_input = raw.as_bytes().to_vec();
    if attempt > 0 {
        hash_input.extend_from_slice(&attempt.to_le_bytes());
    }
    let hash = fnv1a_64(&hash_input);
    let mut suffix = String::with_capacity(9);
    let _ = write!(suffix, "_{hash:08x}");
    if max_len == 0 {
        return format!("{base}{suffix}");
    }
    if max_len <= suffix.len() {
        return suffix.chars().take(max_len).collect();
    }
    let keep = max_len.saturating_sub(suffix.len());
    let prefix: String = base.chars().take(keep).collect();
    format!("{prefix}{suffix}")
}

/// 对消息序列中的所有 `tool_call_id` 执行一致清洗，确保 `ToolCall` 与 `ToolResult` 配对同步更新，
/// 且不同原始 ID 经非法字符替换后永不碰撞为同一个目标 ID。
pub fn sanitize_tool_call_ids(messages: &mut [Message], max_len: usize) {
    let mut mapping: HashMap<String, String> = HashMap::new();
    let mut used: HashSet<String> = HashSet::new();
    let mut resolve = |raw: &str| -> String {
        if let Some(mapped) = mapping.get(raw) {
            return mapped.clone();
        }
        let base = sanitize_single_tool_call_id(raw, max_len);
        let mut candidate = base.clone();
        let mut attempt = 0u32;
        while used.contains(&candidate) {
            candidate = disambiguate_sanitized_id(&base, raw, max_len, attempt);
            attempt = attempt.saturating_add(1);
        }
        used.insert(candidate.clone());
        mapping.insert(raw.to_string(), candidate.clone());
        candidate
    };

    for msg in messages {
        for call in &mut msg.tool_calls {
            call.id = resolve(&call.id);
        }
        if let Some(ref mut id) = msg.tool_call_id {
            *id = resolve(id);
        }
        for block in &mut msg.content {
            match block {
                ContentBlock::ToolUse(call) => {
                    call.id = resolve(&call.id);
                }
                ContentBlock::ToolResult { call_id, .. } => {
                    *call_id = resolve(call_id);
                }
                ContentBlock::Text { .. }
                | ContentBlock::Image { .. }
                | ContentBlock::Thinking { .. } => {}
            }
        }
    }
}

/// 合并相邻同角色的 `User` / `Assistant` 消息（不含跨 `Role::Tool` 合并）。
#[must_use]
pub fn coalesce_adjacent_roles(messages: Vec<Message>) -> Vec<Message> {
    let mut out: Vec<Message> = Vec::with_capacity(messages.len());
    for msg in messages {
        let can_merge = out.last().is_some_and(|prev| {
            prev.role == msg.role
                && matches!(prev.role, Role::User | Role::Assistant)
                && prev.tool_calls.is_empty()
                && msg.tool_calls.is_empty()
        });
        if can_merge && let Some(prev) = out.last_mut() {
            prev.content.extend(msg.content);
        } else {
            out.push(msg);
        }
    }
    out
}

/// 为推理模型剥离不支持的采样、停止词与种子参数，防止上游 400 拒绝。
pub fn strip_unsupported_reasoning_params(params: &mut GenerationParams, is_reasoning: bool) {
    if !is_reasoning {
        return;
    }
    params.temperature = None;
    params.top_p = None;
    params.stop.clear();
    params.seed = None;
}

/// 按既定顺序对 [`ChatRequest`] 应用全部标准化转换。
pub fn apply_request_transforms(req: &mut ChatRequest, cfg: &TransformConfig) {
    if cfg.max_tool_call_id_len > 0 {
        sanitize_tool_call_ids(&mut req.messages, cfg.max_tool_call_id_len);
    }
    if cfg.coalesce_same_role {
        let taken = std::mem::take(&mut req.messages);
        req.messages = coalesce_adjacent_roles(taken);
    }
    if cfg.strip_reasoning_sampling {
        let reasoning = is_reasoning_model_name(&req.params.model);
        strip_unsupported_reasoning_params(&mut req.params, reasoning);
    }
    if cfg.strip_thinking_blocks {
        for msg in &mut req.messages {
            msg.content
                .retain(|b| !matches!(b, ContentBlock::Thinking { .. }));
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use minicoding_core::model::{ToolCall, ToolContent, ToolResultMeta};

    #[test]
    fn sanitize_tool_call_ids_keeps_pairs_consistent_and_bounded() {
        let long_id = format!("call:with/slashes/{}", "x".repeat(60));
        let mut assistant_msg = Message::assistant_text("go");
        assistant_msg.id = "1".into();
        assistant_msg.tool_calls = vec![ToolCall {
            id: long_id.clone(),
            name: "fs.read".into(),
            input: serde_json::json!({}),
        }];
        let mut tool_msg = Message::assistant_text("");
        tool_msg.id = "2".into();
        tool_msg.role = Role::Tool;
        tool_msg.content = vec![ContentBlock::ToolResult {
            call_id: long_id.clone(),
            content: ToolContent::Text("ok".into()),
            is_error: false,
            metadata: ToolResultMeta::default(),
        }];
        tool_msg.tool_call_id = Some(long_id);
        let mut msgs = vec![assistant_msg, tool_msg];

        sanitize_tool_call_ids(&mut msgs, 40);
        let a_id = &msgs[0].tool_calls[0].id;
        let t_id = msgs[1].tool_call_id.as_deref().unwrap();
        assert_eq!(a_id, t_id);
        assert!(a_id.len() <= 40);
        assert!(
            a_id.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        );
    }

    #[test]
    fn coalesce_and_reasoning_strip_work() {
        let mut req = ChatRequest {
            system: String::new(),
            messages: vec![
                Message::user_text("part 1"),
                Message::user_text("part 2"),
                Message::assistant_text("reply"),
            ],
            tools: Vec::new(),
            params: GenerationParams {
                model: "o3-mini".into(),
                temperature: Some(0.7),
                top_p: Some(0.9),
                max_output_tokens: Some(1024),
                stop: vec!["END".into()],
                seed: Some(42),
                thinking_budget_tokens: None,
                cache_key: None,
            },
        };
        apply_request_transforms(
            &mut req,
            &TransformConfig {
                max_tool_call_id_len: 40,
                coalesce_same_role: true,
                strip_reasoning_sampling: true,
                strip_thinking_blocks: true,
            },
        );
        assert_eq!(req.messages.len(), 2);
        assert_eq!(req.messages[0].content.len(), 2);
        assert!(req.params.temperature.is_none());
        assert!(req.params.top_p.is_none());
        assert!(req.params.stop.is_empty());
        assert!(req.params.seed.is_none());
    }

    #[test]
    fn sanitize_tool_call_ids_avoids_collisions_for_distinct_raw_ids() {
        let mut assistant = Message::assistant_text("go");
        assistant.tool_calls = vec![
            ToolCall {
                id: "call:1".into(),
                name: "fs.read".into(),
                input: serde_json::json!({}),
            },
            ToolCall {
                id: "call/1".into(),
                name: "fs.list".into(),
                input: serde_json::json!({}),
            },
        ];
        let mut res1 = Message::assistant_text("");
        res1.role = Role::Tool;
        res1.tool_call_id = Some("call:1".into());
        let mut res2 = Message::assistant_text("");
        res2.role = Role::Tool;
        res2.tool_call_id = Some("call/1".into());
        let mut msgs = vec![assistant, res1, res2];

        sanitize_tool_call_ids(&mut msgs, 40);
        let id1 = &msgs[0].tool_calls[0].id;
        let id2 = &msgs[0].tool_calls[1].id;
        assert_ne!(
            id1, id2,
            "distinct raw IDs must never collide after sanitization"
        );
        assert_eq!(msgs[1].tool_call_id.as_deref(), Some(id1.as_str()));
        assert_eq!(msgs[2].tool_call_id.as_deref(), Some(id2.as_str()));
        assert!(id1.len() <= 40 && id2.len() <= 40);
    }
}
