//! 流式增量聚合器：把 `Delta` 流聚合为最终 `Message`。
//!
//! 处理 `OpenAI` 风格的工具调用分片（`index` 递增、`args_chunk` 增量拼接）。
//! 详见 `design.md` §2.2。

use crate::model::{ContentBlock, Message, StopReason, ToolCall};
use crate::provider::{Delta, ToolCallDelta, Usage};
use std::collections::BTreeMap;

/// 流式增量聚合器。
#[derive(Debug, Default)]
pub struct DeltaAccumulator {
    text: String,
    thinking: String,
    thinking_signature: String,
    tool_calls: BTreeMap<u32, ToolCallAcc>,
    usage: Option<Usage>,
    stop_reason: Option<StopReason>,
}

/// 单个工具调用的增量聚合状态。
#[derive(Debug, Default)]
struct ToolCallAcc {
    id: Option<String>,
    name: Option<String>,
    args: String,
}

impl DeltaAccumulator {
    /// 创建空聚合器。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 推入一个 delta。
    pub fn push(&mut self, delta: Delta) {
        match delta {
            Delta::Text(s) => self.text.push_str(&s),
            Delta::Reasoning(s) => self.thinking.push_str(&s),
            Delta::ThinkingSignature(sig) => self.thinking_signature.push_str(&sig),
            Delta::ToolCall(tc) => self.push_tool_call(tc),
            // 合并语义而非替换——Anthropic 的
            // `message_delta` 只携带 output_tokens，若整包替换会把
            // `message_start` 给出的 input_tokens/cache 计量覆盖为 0。
            Delta::Usage(u) => match &mut self.usage {
                Some(prev) => prev.merge_incremental(&u),
                None => self.usage = Some(u),
            },
            Delta::Stop(reason) => self.stop_reason = Some(reason),
        }
    }

    /// 推入工具调用增量。
    fn push_tool_call(&mut self, tc: ToolCallDelta) {
        let entry = self.tool_calls.entry(tc.index).or_default();
        if tc.id.is_some() {
            entry.id = tc.id;
        }
        if tc.name.is_some() {
            entry.name = tc.name;
        }
        if let Some(chunk) = tc.args_chunk {
            entry.args.push_str(&chunk);
        }
    }

    /// 聚合为最终 assistant 消息。
    #[must_use]
    pub fn finalize(self) -> Message {
        let tool_calls: Vec<ToolCall> = self
            .tool_calls
            .into_iter()
            .map(|(index, acc)| {
                // 坏 args JSON 不静默吞掉：Null 会导致
                // dispatch 报 InvalidInput，但排障时需要知道根因是 provider 输出了
                // 畸形增量参数。
                let input = if acc.args.is_empty() {
                    serde_json::Value::Object(serde_json::Map::new())
                } else {
                    match serde_json::from_str(&acc.args) {
                        Ok(v) => v,
                        Err(e) => {
                            // C-04 / C-07：对畸形参数先脱敏再截断 256 字符后记告警，防止密钥明文或超大载荷灌入日志。
                            let safe_preview: String = crate::policy::redact(&acc.args)
                                .chars()
                                .take(256)
                                .collect();
                            tracing::warn!(
                                tool = ?acc.name,
                                call_id = ?acc.id,
                                args_len = acc.args.len(),
                                args_preview = %safe_preview,
                                error = %e,
                                "malformed tool_call args JSON from provider; dispatching with null input"
                            );
                            serde_json::Value::Null
                        }
                    }
                };
                // 兼容网关漏发或发空 `tool_calls[].id` 时合成唯一非空 call_id，防止并行调用碰撞。
                let id = acc
                    .id
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| format!("call-{index}-{}", ulid::Ulid::new()));
                ToolCall {
                    id,
                    name: acc.name.unwrap_or_default(),
                    input,
                }
            })
            .collect();

        let mut msg = Message::assistant_text(self.text);
        if !self.thinking.is_empty() || !self.thinking_signature.is_empty() {
            let signature =
                (!self.thinking_signature.is_empty()).then_some(self.thinking_signature);
            msg.content.insert(
                0,
                ContentBlock::Thinking {
                    thinking: self.thinking,
                    signature,
                },
            );
        }
        msg.tool_calls = tool_calls;
        // token 计量：provider Usage（output/input/cache_read）落盘到消息元数据，
        // 供 CLI/TUI/Web 展示、/tokens 统计与 eval/metrics.py 真实缓存命中率回放。
        if let Some(u) = &self.usage {
            msg.metadata.tokens = Some(u.output_tokens);
            if u.input_tokens > 0 {
                msg.metadata.input_tokens = Some(u.input_tokens);
            }
            if u.cache_read.is_some_and(|c| c > 0) {
                msg.metadata.cache_read_tokens = u.cache_read;
            }
        }
        msg
    }

    /// 已累积的文本（用于流式渲染）。
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// token 用量统计。
    #[must_use]
    pub fn usage(&self) -> Option<&Usage> {
        self.usage.as_ref()
    }

    /// 停止原因。
    #[must_use]
    pub fn stop_reason(&self) -> Option<&StopReason> {
        self.stop_reason.as_ref()
    }

    /// 是否含工具调用。
    #[must_use]
    pub fn has_tool_calls(&self) -> bool {
        !self.tool_calls.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_only() {
        let mut acc = DeltaAccumulator::new();
        acc.push(Delta::Text("Hello ".into()));
        acc.push(Delta::Text("world".into()));
        acc.push(Delta::Stop(StopReason::EndTurn));
        let msg = acc.finalize();
        assert_eq!(msg.text(), "Hello world");
        assert!(msg.tool_calls.is_empty(), "expected empty: msg.tool_calls");
    }

    #[test]
    fn tool_call_aggregation() {
        let mut acc = DeltaAccumulator::new();
        acc.push(Delta::Text("reading file".into()));
        acc.push(Delta::ToolCall(ToolCallDelta {
            index: 0,
            id: Some("call_1".into()),
            name: Some("fs.read".into()),
            args_chunk: Some("{\"path\":".into()),
        }));
        acc.push(Delta::ToolCall(ToolCallDelta {
            index: 0,
            id: None,
            name: None,
            args_chunk: Some("\"/tmp/a\"}".into()),
        }));
        let msg = acc.finalize();
        assert_eq!(msg.tool_calls.len(), 1);
        assert_eq!(msg.tool_calls[0].name, "fs.read");
        assert_eq!(msg.tool_calls[0].input["path"], "/tmp/a");
    }

    #[test]
    fn preserves_thinking_block_and_signature_before_text() {
        let mut acc = DeltaAccumulator::new();
        acc.push(Delta::Reasoning("step 1 ".into()));
        acc.push(Delta::Reasoning("step 2".into()));
        acc.push(Delta::ThinkingSignature("sig_abc".into()));
        acc.push(Delta::Text("final answer".into()));
        let msg = acc.finalize();
        assert_eq!(msg.text(), "final answer");
        assert!(matches!(
            &msg.content[0],
            ContentBlock::Thinking { thinking, signature: Some(sig) }
                if thinking == "step 1 step 2" && sig == "sig_abc"
        ));
    }

    #[test]
    fn synthesizes_unique_non_empty_id_when_provider_omits_tool_call_id() {
        let mut acc = DeltaAccumulator::new();
        acc.push(Delta::ToolCall(ToolCallDelta {
            index: 0,
            id: None,
            name: Some("fs.read".into()),
            args_chunk: Some("{\"path\":\"a.rs\"}".into()),
        }));
        acc.push(Delta::ToolCall(ToolCallDelta {
            index: 1,
            id: Some("   ".into()),
            name: Some("fs.read".into()),
            args_chunk: Some("{\"path\":\"b.rs\"}".into()),
        }));
        let msg = acc.finalize();
        assert_eq!(msg.tool_calls.len(), 2);
        assert_ne!(msg.tool_calls[0].id, "");
        assert_ne!(msg.tool_calls[1].id, "");
        assert_ne!(msg.tool_calls[0].id, msg.tool_calls[1].id);
    }
}
