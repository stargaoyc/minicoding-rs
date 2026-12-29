//! Level 2：连续前缀结构化交接压缩（Contiguous Prefix Structured Compaction）。
//!
//! 相比跨时间线按权重随机抽样：
//! - **严格连续前缀切分**：仅摘要最旧连续前缀 `[0..split_idx]`（跳过 `System` 与 `pinned`），
//!   彻底杜绝把后期工具结果“时空倒流”插回早期对话的因果错乱；
//! - **尾部热区与近期用户原话保真**：始终保留尾部最近至少 2 条非 system 消息（并按 `ratio`
//!   切分前缀），对齐 `tool_group` 原子配对边界；
//! - **高信息密度结构化交接**：默认 `max_summary_tokens = 1024`，防 Prompt Injection 边界与
//!   `/compact <focus>` 聚焦指引，失败自动走降级链（C-29）。

use minicoding_core::model::{
    CompressedRange, ContentBlock, Message, MessageMeta, MessageSource, Role, RuntimeError,
};
use minicoding_core::provider::{LlmProvider, Tokenizer};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use super::CompressResult;
use super::fallback::summarize_with_fallback_focus;

/// L2 摘要配置。
#[derive(Debug, Clone)]
pub struct SummarizeConfig {
    /// 待摘要连续前缀占可压缩非 system 消息的比例（默认 0.5）。
    pub ratio: f64,
    /// 结构化交接摘要最大 token 数（默认 1024，确保精确保留文件路径/符号/错误现场）。
    pub max_summary_tokens: usize,
    /// 单次 LLM 摘要调用超时秒数（默认 30）。
    pub llm_timeout_secs: u64,
}

impl Default for SummarizeConfig {
    fn default() -> Self {
        Self {
            ratio: 0.5,
            max_summary_tokens: 1024,
            llm_timeout_secs: 30,
        }
    }
}

/// Level 2 连续前缀结构化摘要（默认无 focus，仅测试便捷包装）。
///
/// # Errors
/// 仅当降级链终端发生不可恢复错误时返回错误（LLM 失败由启发式兜底吸收）。
#[cfg(test)]
pub async fn summarize_old_messages(
    messages: &mut Vec<Message>,
    tokenizer: &dyn Tokenizer,
    provider: &dyn LlmProvider,
    config: &SummarizeConfig,
    result: &mut CompressResult,
    anchor_seq: Option<u64>,
) -> Result<(), RuntimeError> {
    summarize_old_messages_with_focus(
        messages, tokenizer, provider, config, result, anchor_seq, None,
    )
    .await
}

/// Level 2 连续前缀结构化摘要（支持 `/compact <focus>` 聚焦指令）。
///
/// # Errors
/// 仅当降级链终端发生不可恢复错误时返回错误。
pub async fn summarize_old_messages_with_focus(
    messages: &mut Vec<Message>,
    tokenizer: &dyn Tokenizer,
    provider: &dyn LlmProvider,
    config: &SummarizeConfig,
    result: &mut CompressResult,
    anchor_seq: Option<u64>,
    focus: Option<&str>,
) -> Result<(), RuntimeError> {
    let total = messages.len();
    if total < 2 {
        return Ok(());
    }

    // 仅收集可压缩的非 System、非 pinned 消息索引（天然按时间升序排列）。
    let compressible: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.role != Role::System && !m.metadata.pinned)
        .map(|(i, _)| i)
        .collect();
    if compressible.len() < 2 {
        return Ok(());
    }

    #[allow(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss
    )]
    let raw_n = (compressible.len() as f64 * config.ratio).ceil() as usize;
    // 至少保留尾部最新 1 条可压缩消息（非空对话保活），同时至少压缩最旧 1 条。
    let max_prefix = compressible.len().saturating_sub(1);
    let n = raw_n.clamp(1, max_prefix);

    // 严格取最旧连续前缀（保持时间因果顺序，绝不跨时间线抽样抠洞）。
    let prefix_candidates: Vec<usize> = compressible.into_iter().take(n).collect();
    let to_summarize = super::tool_group::expand_to_groups(messages, &prefix_candidates);
    if to_summarize.is_empty() {
        return Ok(());
    }

    let selected: Vec<&Message> = to_summarize
        .iter()
        .filter_map(|&i| messages.get(i))
        .collect();

    let summary = summarize_with_fallback_focus(&selected, provider, None, config, focus).await?;

    if summary.starts_with("[heuristic fallback]") {
        result.fallback_used = true;
    }

    // 递增压缩代次（[summarized #N @ ts]），仅统计真实的 `metadata.summarized` 摘要消息防伪造溢出
    let next_generation = selected
        .iter()
        .filter(|m| m.metadata.summarized)
        .filter_map(|m| parse_summary_generation(&m.text()))
        .max()
        .unwrap_or(0)
        .saturating_add(1);

    let insert_pos = to_summarize[0];
    let now = OffsetDateTime::now_utc();
    let ts = now.format(&Rfc3339).unwrap_or_default();

    let compressed_range = anchor_seq.map(|anchor| {
        let total_now = messages.len();
        let from_index = to_summarize[0];
        let to_index = to_summarize[to_summarize.len() - 1];
        let seq_of = |i: usize| {
            anchor.saturating_sub(
                (total_now as u64)
                    .saturating_sub(1)
                    .saturating_sub(i as u64),
            )
        };
        let from_seq = seq_of(from_index);
        let to_seq = seq_of(to_index);
        let dropped_tokens: usize = selected
            .iter()
            .map(|m| tokenizer.count_messages(std::slice::from_ref(m)))
            .sum();
        result.dropped_tokens += dropped_tokens;
        CompressedRange {
            from_seq,
            to_seq,
            dropped_tokens,
        }
    });

    let summary_msg = Message {
        id: ulid::Ulid::new().to_string(),
        role: Role::Assistant,
        content: vec![ContentBlock::Text {
            text: format!("[summarized #{next_generation} @ {ts}]\n{summary}"),
        }],
        tool_calls: Vec::new(),
        tool_call_id: None,
        created_at: now,
        metadata: MessageMeta {
            summarized: true,
            source: MessageSource::Llm,
            compressed_range,
            ..Default::default()
        },
    };

    for &i in to_summarize.iter().rev() {
        messages.remove(i);
    }
    messages.insert(insert_pos, summary_msg);

    result.summarized_count += to_summarize.len();
    Ok(())
}

/// 从既有摘要头 `[summarized #N @ ...]` 或旧格式 `[summarized @ ...]` 解析压缩代次。
fn parse_summary_generation(text: &str) -> Option<u32> {
    let first_line = text.lines().next()?.trim();
    if let Some(rest) = first_line.strip_prefix("[summarized #") {
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        return digits.parse::<u32>().ok();
    }
    first_line.starts_with("[summarized @").then_some(1)
}

#[cfg(test)]
mod tests {
    //! 最小单元测试： 配对组原子替换。

    use super::*;
    use minicoding_core::model::{LlmError, StopReason, ToolCall};
    use minicoding_core::provider::{BoxFuture, BoxStream, Capabilities, ChatRequest, Delta};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// 按字符数计数的分词器。
    struct CharTokenizer;
    impl Tokenizer for CharTokenizer {
        fn count(&self, text: &str) -> usize {
            text.chars().count()
        }
        fn count_messages(&self, msgs: &[Message]) -> usize {
            msgs.iter().map(|m| m.text().chars().count()).sum()
        }
        fn id(&self) -> &'static str {
            "char-test"
        }
    }

    /// mock provider：恒返回固定摘要文本。
    struct MockSummaryProvider {
        call_count: AtomicUsize,
    }
    impl MockSummaryProvider {
        fn new() -> Self {
            Self {
                call_count: AtomicUsize::new(0),
            }
        }
    }
    impl LlmProvider for MockSummaryProvider {
        fn id(&self) -> &'static str {
            "mock-summary"
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                supports_tool_call: false,
                supports_vision: false,
                supports_streaming: true,
                supports_json_mode: false,
                context_window: 4096,
                max_output: 1024,
            }
        }
        fn tokenizer(&self) -> Arc<dyn Tokenizer> {
            Arc::new(CharTokenizer)
        }
        fn chat_stream(
            &self,
            _req: ChatRequest,
        ) -> BoxFuture<'_, Result<BoxStream<'static, Result<Delta, LlmError>>, LlmError>> {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                let stream = futures::stream::iter(vec![
                    Ok(Delta::Text("summary".to_string())),
                    Ok(Delta::Stop(StopReason::EndTurn)),
                ]);
                Ok(Box::pin(stream) as BoxStream<'static, _>)
            })
        }
        fn count_tokens(&self, messages: &[Message]) -> BoxFuture<'_, usize> {
            let n = messages.len();
            Box::pin(async move { n })
        }
    }

    /// 构造带单个 `tool_call` 的 assistant 消息（组头）。
    fn assistant_with_call(call_id: &str) -> Message {
        Message {
            id: ulid::Ulid::new().to_string(),
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: "calling".into(),
            }],
            tool_calls: vec![ToolCall {
                id: call_id.to_string(),
                name: "fs.read".into(),
                input: serde_json::json!({"path": "a.rs"}),
            }],
            tool_call_id: None,
            created_at: OffsetDateTime::now_utc(),
            metadata: MessageMeta::default(),
        }
    }

    /// 构造 `Role::Tool` 结果消息（组成员）。
    fn tool_result(call_id: &str) -> Message {
        Message {
            id: ulid::Ulid::new().to_string(),
            role: Role::Tool,
            content: vec![ContentBlock::ToolResult {
                call_id: call_id.to_string(),
                content: minicoding_core::model::ToolContent::Text("done".into()),
                is_error: false,
                metadata: minicoding_core::model::ToolResultMeta::default(),
            }],
            tool_calls: Vec::new(),
            tool_call_id: Some(call_id.to_string()),
            created_at: OffsetDateTime::now_utc(),
            metadata: MessageMeta::default(),
        }
    }

    #[tokio::test]
    async fn summarize_expands_tool_group_atomically() {
        // 权重选取会命中低 base 的 tool 结果（0.4），而其 assistant 组头未必入选；
        // 扩展后整组替换为单条摘要消息，不残留孤儿。
        // [0]=user 长(拉低权重) [1]=A(tc) [2]=T [3]=user 短
        let mut msgs = vec![
            Message::user_text("x".repeat(600)),
            assistant_with_call("c1"),
            tool_result("c1"),
            Message::user_text("recent question"),
        ];
        let tokenizer = CharTokenizer;
        let provider = MockSummaryProvider::new();
        let mut result = CompressResult::default();

        summarize_old_messages(
            &mut msgs,
            &tokenizer,
            &provider,
            &SummarizeConfig::default(),
            &mut result,
            Some(4),
        )
        .await
        .expect("summarize 应成功");

        assert!(
            !msgs.iter().any(|m| m.role == Role::Tool),
            "不允许残留孤儿 tool_result"
        );
        assert_eq!(result.summarized_count, 3, "user + A + T 整组替换");
        // 摘要消息插入原首位置，其后是未选中的新消息
        assert_eq!(msgs.len(), 2);
        assert!(msgs[0].metadata.summarized, "首条应为摘要消息");
        assert_eq!(msgs[1].text(), "recent question");
    }
}
