//! 正交 V2 上下文压缩管道编排（RFC-0003 Stage 1）。
//!
//! 配合入口层 `ToolOutputSpillMiddleware`（Tier 0）构成 **Tier 0 + 正交三级** 架构，
//! 采用高/低双水位滞回（默认 85% 触发 → 压至 ~60% 目标）以最大化 Prompt Cache 命中率：
//!
//! - **Level 1 前缀块级观测遮罩（`mask.rs`）**：零 LLM 成本、可逆；保护尾部最近轮次，
//!   按时间顺序将旧 `ToolResult` 折叠为单行存根（保留 `spill.read` 指针与报错尾部）；
//! - **Level 2 连续前缀结构化交接（`summarize.rs` + `fallback.rs`）**：有 LLM 成本、保语义；
//!   对最旧连续前缀 `[0..split_idx]` 生成 6 段式结构化交接摘要（带 `<transcript_data>`
//!   防注入边界与 `/compact <focus>` 支持），彻底避免跨时间线抠洞；
//! - **Level 3 按 Token 精确前缀硬截断（`hard_truncate.rs`）**：零 LLM 成本硬收敛安全网
//!   （合并取代原按固定条数盲砍的冗余 `rolling.rs`）。

use minicoding_core::model::{Message, RuntimeError};
use minicoding_core::provider::{LlmProvider, Tokenizer};
use tracing::Instrument;

use super::budget::TokenBudget;

pub mod circuit_breaker;
#[cfg(test)]
pub mod clip;
pub mod fallback;
pub mod hard_truncate;
pub mod mask;
pub mod post_compact;
pub mod predictive;
pub mod state_keep;
pub mod summarize;
mod tool_group;

pub use circuit_breaker::{CircuitBreaker, CircuitBreakerConfig};
pub use fallback::{summarize_with_fallback, summarize_with_fallback_focus};
pub use hard_truncate::hard_truncate;
pub use mask::{MaskConfig, mask_old_observations};
pub use post_compact::{PostCompactConfig, extract_read_files, inject_post_compact};
pub use predictive::{PredictiveTracker, should_predict_compact};
pub use state_keep::StateKeep;
pub use summarize::{SummarizeConfig, summarize_old_messages_with_focus};

/// 压缩触发阶段（三轴 Compaction 模型：轮前 / 轮中工具循环 / 模型切换 / 手动 `/compact`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompactionPhase {
    #[default]
    PreTurn,
    MidTurn,
    ModelSwitch,
    Manual,
}

/// 压缩结果统计（记录各级压缩的执行情况）。
#[derive(Debug, Clone, Default)]
pub struct CompressResult {
    /// Level 1 观测遮罩/裁剪的 `tool_result` 块数（兼容指标名）。
    pub clipped_count: usize,
    /// Level 1 前缀块级观测遮罩的 `tool_result` 块数。
    pub masked_count: usize,
    /// Level 2 连续前缀摘要替换的消息数。
    pub summarized_count: usize,
    /// 保留兼容字段（正交 V2 管道不再使用固定条数滚动窗口）。
    pub dropped_count: usize,
    /// Level 3 硬截断丢弃的消息数。
    pub truncated_count: usize,
    /// Level 2 是否降级到启发式兜底（C-29 降级链）。
    pub fallback_used: bool,
    /// Level 3 丢弃消息的序号区间 `(from_seq, to_seq)`。
    pub dropped_range: Option<(u64, u64)>,
    /// 被替代/被丢弃消息的总 token 数。
    pub dropped_tokens: usize,
}

/// 计算消息序列的 token 数。
fn token_count(messages: &[Message], tokenizer: &dyn Tokenizer) -> usize {
    tokenizer.count_messages(messages)
}

/// 由消息序号锚点推算 index `i` 对应的事件序号。
fn seq_of(i: usize, total: usize, anchor_seq: u64) -> u64 {
    anchor_seq.saturating_sub(total as u64 - 1 - i as u64)
}

/// 正交 V2 压缩管道入口（兼容既有签名，默认 `CompactionPhase::PreTurn` 无 focus）。
///
/// # Errors
/// 仅当压缩管道发生不可恢复错误时返回 `RuntimeError`（L2 摘要内置启发式降级兜底）。
pub async fn compress_pipeline(
    messages: &mut Vec<Message>,
    tokenizer: &dyn Tokenizer,
    budget: &TokenBudget,
    provider: Option<&dyn LlmProvider>,
    anchor_seq: Option<u64>,
    summarize_config: &SummarizeConfig,
) -> Result<CompressResult, RuntimeError> {
    compress_pipeline_with_options(
        messages,
        tokenizer,
        budget,
        provider,
        anchor_seq,
        summarize_config,
        CompactionPhase::PreTurn,
        None,
    )
    .await
}

/// 正交 V2 压缩管道完整入口（支持触发阶段 `CompactionPhase` 与 `/compact <focus>`）。
///
/// 按 L1 前缀观测遮罩 → L2 连续前缀结构化交接 → L3 按 token 硬截断递进；
/// 目标水位采用 `budget.target_threshold()`（低水位滞回），`Manual` 模式下强制执行一次 L2 交接。
///
/// # Errors
/// 仅当压缩管道发生不可恢复错误时返回 `RuntimeError`。
#[allow(clippy::too_many_arguments)]
pub async fn compress_pipeline_with_options(
    messages: &mut Vec<Message>,
    tokenizer: &dyn Tokenizer,
    budget: &TokenBudget,
    provider: Option<&dyn LlmProvider>,
    anchor_seq: Option<u64>,
    summarize_config: &SummarizeConfig,
    phase: CompactionPhase,
    focus: Option<&str>,
) -> Result<CompressResult, RuntimeError> {
    let mut result = CompressResult::default();
    let high_threshold = budget.compact_threshold();
    let target_threshold = budget.target_threshold();

    // Level 1: 前缀块级观测遮罩（同步、零 LLM 成本、保护尾部热区、压至低水位即停）
    {
        let _span = tracing::info_span!("compress", level = "L1", ?phase).entered();
        mask::mask_old_observations(
            messages,
            &MaskConfig::default(),
            tokenizer,
            target_threshold,
            &mut result,
        );
    }
    if phase != CompactionPhase::Manual && token_count(messages, tokenizer) <= target_threshold {
        return Ok(result);
    }

    // Level 2: 连续前缀结构化交接摘要（需 provider，异步调 LLM）
    if let Some(p) = provider {
        summarize_old_messages_with_focus(
            messages,
            tokenizer,
            p,
            summarize_config,
            &mut result,
            anchor_seq,
            focus,
        )
        .instrument(tracing::info_span!("compress", level = "L2", ?phase))
        .await?;
        if token_count(messages, tokenizer) <= high_threshold {
            return Ok(result);
        }
    }

    // Level 3: 按 token 精确前缀硬截断兜底（直接取代冗余固定窗口 rolling.rs）
    if token_count(messages, tokenizer) > high_threshold {
        let _span = tracing::info_span!("compress", level = "L3", ?phase).entered();
        hard_truncate(messages, tokenizer, budget, &mut result, anchor_seq);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::super::budget::TokenBudget;
    use super::*;
    use minicoding_core::model::{
        ContentBlock, LlmError, Message, MessageMeta, Role, StopReason, ToolCallId, ToolContent,
    };
    use minicoding_core::provider::{
        BoxFuture, BoxStream, Capabilities, ChatRequest, Delta, LlmProvider, Tokenizer,
    };
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// 按字符数计数的分词器（1 字符 = 1 token，含 `tool_result` 文本内容）。
    struct CharTokenizer;

    impl Tokenizer for CharTokenizer {
        fn count(&self, text: &str) -> usize {
            text.chars().count()
        }
        fn count_messages(&self, msgs: &[Message]) -> usize {
            msgs.iter()
                .map(|m| {
                    let mut total = 0;
                    for block in &m.content {
                        match block {
                            ContentBlock::Text { text } => total += text.chars().count(),
                            ContentBlock::ToolResult { content, .. } => {
                                if let ToolContent::Text(t) = content {
                                    total += t.chars().count();
                                }
                            }
                            ContentBlock::Image { .. }
                            | ContentBlock::ToolUse(_)
                            | ContentBlock::Thinking { .. } => {}
                        }
                    }
                    total
                })
                .sum()
        }
        fn id(&self) -> &'static str {
            "char-test"
        }
    }

    /// mock `LlmProvider`：`chat_stream` 返回固定摘要文本，记录调用次数。
    struct MockSummaryProvider {
        call_count: AtomicUsize,
    }

    impl MockSummaryProvider {
        fn new() -> Self {
            Self {
                call_count: AtomicUsize::new(0),
            }
        }

        fn call_count(&self) -> usize {
            self.call_count.load(Ordering::SeqCst)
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
                    Ok(Delta::Text("short summary".to_string())),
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

    /// 构造 `tool_result` 消息（用于 L1 裁剪测试）。
    fn make_tool_result_msg(text: &str) -> Message {
        Message {
            id: ulid::Ulid::new().to_string(),
            role: Role::Tool,
            content: vec![ContentBlock::ToolResult {
                call_id: String::new() as ToolCallId,
                content: ToolContent::Text(text.to_string()),
                is_error: false,
                metadata: minicoding_core::model::ToolResultMeta::default(),
            }],
            tool_calls: Vec::new(),
            tool_call_id: None,
            created_at: time::OffsetDateTime::now_utc(),
            metadata: MessageMeta::default(),
        }
    }

    // === 场景 1：消息 token 未超阈值时，pipeline 不修改消息 ===

    #[tokio::test]
    async fn under_threshold_no_modification() {
        let tokenizer = CharTokenizer;
        let budget = TokenBudget::new(10_000); // threshold = (10000-4096-1024)*0.85 = 4148
        let mut msgs = vec![Message::user_text("hello"), Message::user_text("world")];
        // 10 tokens < 4148，不应触发任何压缩级别
        let result = compress_pipeline(
            &mut msgs,
            &tokenizer,
            &budget,
            None,
            None,
            &SummarizeConfig::default(),
        )
        .await
        .expect("compress_pipeline 应成功");
        assert_eq!(result.clipped_count, 0);
        assert_eq!(result.summarized_count, 0);
        assert_eq!(result.dropped_count, 0);
        assert_eq!(result.truncated_count, 0);
        assert_eq!(msgs.len(), 2, "消息不应被修改");
    }

    // === 场景 2：消息超阈值时，L1 clip 裁剪工具结果 ===

    #[tokio::test]
    async fn l1_clips_large_tool_result() {
        let tokenizer = CharTokenizer;
        // 用大窗口让 threshold 足够高，使 L1 裁剪后不再触发 L3/L4
        // threshold = (10000 - 100) * 0.85 = 8415
        let budget = TokenBudget {
            context_window: 10_000,
            reserved_output: 100,
            safety_margin: 0,
            ratio: 0.85,
        };
        // 9000 字符 > 8415 threshold，触发压缩
        let big = "x".repeat(9_000);
        let mut msgs = vec![make_tool_result_msg(&big)];
        let tokens_before = tokenizer.count_messages(&msgs);
        assert!(tokens_before > budget.compact_threshold());

        let result = compress_pipeline(
            &mut msgs,
            &tokenizer,
            &budget,
            None,
            None,
            &SummarizeConfig::default(),
        )
        .await
        .expect("compress_pipeline 应成功");
        // L1 应裁剪该 tool_result（9000 > 2000 阈值字符）
        assert!(result.clipped_count > 0, "L1 应裁剪大 tool_result");
        // 裁剪后应降至阈值下，L3/L4 不触发
        assert_eq!(result.dropped_count, 0, "L3 不应触发");
        assert_eq!(result.truncated_count, 0, "L4 不应触发");
        assert!(
            tokenizer.count_messages(&msgs) <= budget.compact_threshold(),
            "裁剪后应低于阈值"
        );
    }

    // === 场景 3：L1 不足且无 provider 时直接降级 L3 token 精确硬截断 ===

    #[tokio::test]
    async fn l3_hard_truncate_when_l1_insufficient_no_provider() {
        let tokenizer = CharTokenizer;
        // threshold = (6000 - 100) * 0.85 = 5015
        let budget = TokenBudget {
            context_window: 6_000,
            reserved_output: 100,
            safety_margin: 0,
            ratio: 0.85,
        };
        // 30 条 × 200 字符 = 6000 tokens > 5015；丢弃最旧 5 条剩 25 条 (5000 <= 5015)
        let mut msgs: Vec<Message> = (0..30)
            .map(|_| Message::user_text("x".repeat(200)))
            .collect();
        let tokens_before = tokenizer.count_messages(&msgs);
        assert!(tokens_before > budget.compact_threshold());

        let result = compress_pipeline(
            &mut msgs,
            &tokenizer,
            &budget,
            None,
            Some(30),
            &SummarizeConfig::default(),
        )
        .await
        .expect("compress_pipeline 应成功");
        assert_eq!(result.clipped_count, 0, "L1 不应遮罩纯文本消息");
        assert_eq!(result.summarized_count, 0, "无 provider 时 L2 应跳过");
        assert_eq!(
            result.truncated_count, 5,
            "L3 应按 token 精确丢弃 5 条最旧消息"
        );
        assert_eq!(result.dropped_range, Some((1, 5)));
        assert_eq!(result.dropped_tokens, 1_000);
        assert_eq!(msgs.len(), 25);
        assert!(tokenizer.count_messages(&msgs) <= budget.compact_threshold());
    }

    // === 场景 4：极小窗口下 L3 hard_truncate 精确收敛 ===

    #[tokio::test]
    async fn l3_hard_truncate_converges_on_tiny_window() {
        let tokenizer = CharTokenizer;
        // threshold = 200 * 0.85 = 170
        let budget = TokenBudget {
            context_window: 200,
            reserved_output: 0,
            safety_margin: 0,
            ratio: 0.85,
        };
        // 30 条 × 10 字符 = 300 > 170；需丢弃 13 条剩 17 条 (170 <= 170)
        let mut msgs: Vec<Message> = (0..30).map(|_| Message::user_text("0123456789")).collect();
        let tokens_before = tokenizer.count_messages(&msgs);
        assert!(tokens_before > budget.compact_threshold());

        let result = compress_pipeline(
            &mut msgs,
            &tokenizer,
            &budget,
            None,
            Some(30),
            &SummarizeConfig::default(),
        )
        .await
        .expect("compress_pipeline 应成功");
        assert_eq!(result.truncated_count, 13);
        assert_eq!(result.dropped_range, Some((1, 13)));
        assert_eq!(result.dropped_tokens, 130);
        assert!(
            tokenizer.count_messages(&msgs) <= budget.compact_threshold(),
            "L3 后应降至阈值下: {}",
            tokenizer.count_messages(&msgs)
        );
    }

    // === 场景 5：有 provider 时 L2 summarize 被调用 ===

    #[tokio::test]
    async fn l2_summarize_with_provider() {
        let tokenizer = CharTokenizer;
        // threshold = (6000 - 100) * 0.85 = 5015
        let budget = TokenBudget {
            context_window: 6_000,
            reserved_output: 100,
            safety_margin: 0,
            ratio: 0.85,
        };
        // 10 条 × 600 字符 = 6000 > 5015
        let mut msgs: Vec<Message> = (0..10)
            .map(|_| Message::user_text("x".repeat(600)))
            .collect();
        let tokens_before = tokenizer.count_messages(&msgs);
        assert!(tokens_before > budget.compact_threshold());

        let provider = MockSummaryProvider::new();
        let result = compress_pipeline(
            &mut msgs,
            &tokenizer,
            &budget,
            Some(&provider),
            Some(10),
            &SummarizeConfig::default(),
        )
        .await
        .expect("compress_pipeline 应成功");
        // L2 应摘要 5 条（ratio=0.5，10 条 × 0.5 = 5）
        assert!(
            result.summarized_count > 0,
            "L2 应摘要消息: summarized_count={}",
            result.summarized_count
        );
        assert_eq!(result.summarized_count, 5, "L2 应摘要 5 条（10 × 0.5）");
        assert!(
            provider.call_count() > 0,
            "provider 应被调用: call_count={}",
            provider.call_count()
        );
        // 10 - 5 + 1(摘要消息) = 6 条
        assert_eq!(msgs.len(), 6, "摘要后应剩 6 条（5 原文 + 1 摘要）");
        // 摘要后 token 应降至阈值下
        assert!(
            tokenizer.count_messages(&msgs) <= budget.compact_threshold(),
            "L2 后应低于阈值: {}",
            tokenizer.count_messages(&msgs)
        );
        // 摘要消息应带压缩追溯区间（10 条中权重最低的 5 条被替代）
        let summary_msg = msgs
            .iter()
            .find(|m| m.metadata.summarized)
            .expect("应有摘要消息");
        let range = summary_msg
            .metadata
            .compressed_range
            .as_ref()
            .expect("摘要消息应有 compressed_range");
        assert!(
            range.from_seq >= 1 && range.to_seq <= 10,
            "区间应在 [1,10] 内: {range:?}"
        );
        assert!(range.dropped_tokens > 0, "应记录被替代 token 量: {range:?}");
    }
}
