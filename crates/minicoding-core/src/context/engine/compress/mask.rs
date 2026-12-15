//! Level 1：前缀块级观测遮罩（Prefix Block Observation Masking，RFC-0003 Stage 1）。
//!
//! 相比传统按体积降序裁剪：
//! - **时间局部性保护**：严格锁定尾部最近 `keep_recent_turns` 个非 system 交互轮次，
//!   绝不损毁模型刚刚获取、马上要消费的最新观测；
//! - **前缀顺序清理**：按时间从旧到新依次将旧 `ContentBlock::ToolResult` 折叠为单行可逆存根，
//!   保留 `Assistant` 思考链、工具名与调用参数，最小化历史 KV Cache 破坏；
//! - **可逆指针保留**：若原文包含 `ToolOutputSpillMiddleware` 落盘的 `call_id`，
//!   存根保留 `spill.read` 指针；对失败工具结果（`is_error == true`）额外保留尾部关键错误行；
//! - **低水位滞回停止**：压缩目标为 `target_threshold`（约 60% 低水位），单次腾出足够净空。

use super::CompressResult;
use minicoding_core::model::{ContentBlock, Message, Role, ToolContent};
use minicoding_core::provider::Tokenizer;

/// 前缀块级观测遮罩配置。
#[derive(Debug, Clone)]
pub struct MaskConfig {
    /// 尾部保护的最近非 system 消息数（至少保护最近若干工具交互，默认 6）。
    pub protect_tail_messages: usize,
    /// 触发遮罩的最小 `ToolResult` 字符数（过短结果本身已紧凑，默认 400）。
    pub min_mask_chars: usize,
    /// 对错误工具结果（`is_error = true`）保留的尾部字符数（默认 320）。
    pub error_tail_chars: usize,
    /// 常规存根保留的首行预览字符数（默认 120）。
    pub head_preview_chars: usize,
}

impl Default for MaskConfig {
    fn default() -> Self {
        Self {
            protect_tail_messages: 6,
            min_mask_chars: 400,
            error_tail_chars: 320,
            head_preview_chars: 120,
        }
    }
}

/// 按时间从旧到新执行前缀块级观测遮罩，直到回落至 `target_threshold` 以下。
pub fn mask_old_observations(
    messages: &mut [Message],
    config: &MaskConfig,
    tokenizer: &dyn Tokenizer,
    target_threshold: usize,
    result: &mut CompressResult,
) {
    if tokenizer.count_messages(messages) <= target_threshold {
        return;
    }

    // 计算尾部保护边界：仅当消息总数显著大于保护窗口时跳过尾部；
    // 单条/极少消息超大时仍允许遮罩（保证单条巨型 ToolResult 场景可达）。
    let non_system_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role != Role::System)
        .map(|(i, _)| i)
        .collect();
    let protect_count = if non_system_indices.len() > config.protect_tail_messages {
        config.protect_tail_messages
    } else {
        0
    };
    let maskable_end = non_system_indices
        .len()
        .saturating_sub(protect_count);
    let maskable_indices = &non_system_indices[..maskable_end];

    for &mi in maskable_indices {
        if tokenizer.count_messages(messages) <= target_threshold {
            break;
        }
        if messages[mi].metadata.pinned {
            continue;
        }
        let mut msg_masked = false;
        for block in &mut messages[mi].content {
            if let ContentBlock::ToolResult {
                call_id,
                content,
                is_error,
                ..
            } = block
                && mask_tool_content(call_id, content, *is_error, config)
            {
                result.clipped_count += 1;
                result.masked_count += 1;
                msg_masked = true;
            }
        }
        if msg_masked && tokenizer.count_messages(messages) <= target_threshold {
            break;
        }
    }
}

fn mask_tool_content(
    call_id: &str,
    content: &mut ToolContent,
    is_error: bool,
    config: &MaskConfig,
) -> bool {
    match content {
        ToolContent::Text(text) => {
            let char_len = text.chars().count();
            if char_len <= config.min_mask_chars || text.starts_with("[observation masked:") {
                return false;
            }
            let stub = build_mask_stub(call_id, text, is_error, config);
            if stub.chars().count() < char_len {
                *text = stub;
                true
            } else {
                false
            }
        }
        ToolContent::Json(val) => {
            let Ok(pretty) = serde_json::to_string_pretty(val) else {
                return false;
            };
            let char_len = pretty.chars().count();
            if char_len <= config.min_mask_chars {
                return false;
            }
            let stub = build_mask_stub(call_id, &pretty, is_error, config);
            if stub.chars().count() < char_len {
                *val = serde_json::Value::String(stub);
                true
            } else {
                false
            }
        }
        ToolContent::Mixed(parts) => {
            let mut any = false;
            for part in parts {
                if mask_tool_content(call_id, part, is_error, config) {
                    any = true;
                }
            }
            any
        }
        ToolContent::Image { .. } => false,
    }
}

fn build_mask_stub(call_id: &str, raw: &str, is_error: bool, config: &MaskConfig) -> String {
    let total_chars = raw.chars().count();
    let total_lines = raw.lines().count();
    let spill_hint = extract_spill_call_id(raw)
        .map(|sid| format!("; full log available via spill.read(call_id=\"{sid}\")"))
        .unwrap_or_default();
    let id_tag = if call_id.is_empty() {
        String::new()
    } else {
        format!(" call_id={call_id}")
    };

    if is_error {
        let tail_start = total_chars.saturating_sub(config.error_tail_chars);
        let tail: String = raw.chars().skip(tail_start).collect();
        return format!(
            "[observation masked:{id_tag} error_output {total_lines} lines / {total_chars} chars{spill_hint}]\n{tail}"
        );
    }

    let first_line = raw
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    let preview: String = first_line.chars().take(config.head_preview_chars).collect();
    format!(
        "[observation masked:{id_tag} {total_lines} lines / {total_chars} chars omitted{spill_hint}] preview: {preview}"
    )
}

fn extract_spill_call_id(text: &str) -> Option<&str> {
    let marker = "saved for call_id=";
    let rest = text.split_once(marker)?.1;
    let id = rest.split_whitespace().next()?;
    let cleaned = id.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-');
    (!cleaned.is_empty()).then_some(cleaned)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use minicoding_core::model::{MessageMeta, ToolCallId, ToolResultMeta};
    use time::OffsetDateTime;

    struct CharTokenizer;
    impl Tokenizer for CharTokenizer {
        fn count(&self, text: &str) -> usize {
            text.chars().count()
        }
        fn count_messages(&self, msgs: &[Message]) -> usize {
            msgs.iter()
                .map(|m| {
                    m.content
                        .iter()
                        .map(|b| match b {
                            ContentBlock::Text { text } => text.chars().count(),
                            ContentBlock::ToolResult {
                                content: ToolContent::Text(t),
                                ..
                            } => t.chars().count(),
                            _ => 0,
                        })
                        .sum::<usize>()
                })
                .sum()
        }
        fn id(&self) -> &'static str {
            "char"
        }
    }

    fn make_tool_msg(call_id: &str, text: &str, is_error: bool) -> Message {
        Message {
            id: ulid::Ulid::new().to_string(),
            role: Role::Tool,
            content: vec![ContentBlock::ToolResult {
                call_id: call_id.to_string() as ToolCallId,
                content: ToolContent::Text(text.to_string()),
                is_error,
                metadata: ToolResultMeta::default(),
            }],
            tool_calls: Vec::new(),
            tool_call_id: Some(call_id.to_string()),
            created_at: OffsetDateTime::UNIX_EPOCH,
            metadata: MessageMeta::default(),
        }
    }

    #[test]
    fn masks_oldest_prefix_first_and_protects_recent_tail() {
        let mut msgs = vec![
            make_tool_msg("old_1", &"old-output-line\n".repeat(120), false),
            make_tool_msg("old_2", &"older-output-line\n".repeat(120), false),
            Message::user_text("recent 1"),
            Message::assistant_text("recent 2"),
            Message::user_text("recent 3"),
            Message::assistant_text("recent 4"),
            Message::user_text("recent 5"),
            make_tool_msg("recent_big", &"CRITICAL_RECENT_LOG\n".repeat(300), false),
        ];
        let mut res = CompressResult::default();
        mask_old_observations(
            &mut msgs,
            &MaskConfig::default(),
            &CharTokenizer,
            100,
            &mut res,
        );
        assert_eq!(res.masked_count, 2);
        // Old prefix masked
        if let ContentBlock::ToolResult {
            content: ToolContent::Text(ref t),
            ..
        } = msgs[0].content[0]
        {
            assert!(t.starts_with("[observation masked: call_id=old_1"));
        } else {
            panic!("expected text");
        }
        // Recent tail untouched even though it is the largest message!
        if let ContentBlock::ToolResult {
            content: ToolContent::Text(ref t),
            ..
        } = msgs[7].content[0]
        {
            assert!(t.starts_with("CRITICAL_RECENT_LOG"));
        } else {
            panic!("expected text");
        }
    }

    #[test]
    fn preserves_spill_read_pointer_and_error_tail() {
        let spilled = format!(
            "{}\n[output spilled: 50000 bytes, 900 lines saved for call_id=call_xyz — use spill.read]",
            "log line\n".repeat(100)
        );
        let err_log = format!("{}FATAL_ASSERTION_LINE_42", "compile step\n".repeat(80));
        let mut msgs = vec![
            make_tool_msg("call_xyz", &spilled, false),
            make_tool_msg("call_err", &err_log, true),
        ];
        let mut res = CompressResult::default();
        mask_old_observations(
            &mut msgs,
            &MaskConfig::default(),
            &CharTokenizer,
            10,
            &mut res,
        );
        assert_eq!(res.masked_count, 2);
        if let ContentBlock::ToolResult {
            content: ToolContent::Text(ref t),
            ..
        } = msgs[0].content[0]
        {
            assert!(t.contains("spill.read(call_id=\"call_xyz\")"));
        }
        if let ContentBlock::ToolResult {
            content: ToolContent::Text(ref t),
            ..
        } = msgs[1].content[0]
        {
            assert!(t.contains("FATAL_ASSERTION_LINE_42"));
        }
    }
}
