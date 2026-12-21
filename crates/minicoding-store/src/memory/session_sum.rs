//! 统一会话摘要适配器（委托 `minicoding_core::context::summarize_with_fallback_focus`，消除双轨摘要实现）。

use std::sync::Arc;

use minicoding_core::context::{SummarizeConfig, summarize_with_fallback_focus};
use minicoding_core::memory::SessionSummarizer as SessionSummarizerTrait;
use minicoding_core::model::{MemoryError, Message};
use minicoding_core::otel::span_name;
use minicoding_core::provider::{BoxFuture, LlmProvider};

const SESSION_SUMMARY_MAX_TOKENS: usize = 512;
const SESSION_SUMMARY_TIMEOUT_SECS: u64 = 30;
const SESSION_SUMMARY_FOCUS: &str = "Produce a concise session summary (<= 500 chars) covering goals, key files changed, and outcome.";

/// 会话摘要生成器实现：复用核心压缩降级链（主 provider → 备用 provider → 启发式兜底）。
pub struct SessionSummarizerImpl {
    primary: Arc<dyn LlmProvider>,
    secondary: Option<Arc<dyn LlmProvider>>,
}

impl SessionSummarizerImpl {
    /// 构造摘要生成器。
    #[must_use]
    pub fn new(primary: Arc<dyn LlmProvider>, secondary: Option<Arc<dyn LlmProvider>>) -> Self {
        Self { primary, secondary }
    }

    /// 生成会话摘要（委托核心降级链，超时/故障自动回退启发式摘要）。
    ///
    /// # Errors
    /// 仅当底层不可恢复错误发生时返回 `MemoryError`（常规失败由启发式兜底吸收）。
    #[tracing::instrument(skip(self, messages), fields(otel.name = span_name::LLM_CHAT_STREAM, memory.type = "session_summary"))]
    pub async fn summarize(&self, messages: &[Message]) -> Result<String, MemoryError> {
        if messages.is_empty() {
            return Ok(String::new());
        }
        let refs: Vec<&Message> = messages.iter().collect();
        let cfg = SummarizeConfig {
            ratio: 1.0,
            max_summary_tokens: SESSION_SUMMARY_MAX_TOKENS,
            llm_timeout_secs: SESSION_SUMMARY_TIMEOUT_SECS,
        };
        let summary = summarize_with_fallback_focus(
            &refs,
            self.primary.as_ref(),
            self.secondary.as_deref(),
            &cfg,
            Some(SESSION_SUMMARY_FOCUS),
        )
        .await
        .map_err(|e| MemoryError::Serialize(e.to_string()))?;
        Ok(summary)
    }
}

impl SessionSummarizerTrait for SessionSummarizerImpl {
    fn summarize<'a>(
        &'a self,
        messages: &'a [Message],
    ) -> BoxFuture<'a, Result<String, MemoryError>> {
        Box::pin(Self::summarize(self, messages))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use minicoding_core::model::{LlmError, StopReason};
    use minicoding_core::provider::{BoxStream, Capabilities, ChatRequest, Delta, Tokenizer};

    struct DummyTokenizer;
    impl Tokenizer for DummyTokenizer {
        fn count(&self, text: &str) -> usize {
            text.chars().count()
        }
        fn count_messages(&self, msgs: &[Message]) -> usize {
            msgs.iter().map(|m| m.text().chars().count()).sum()
        }
        fn id(&self) -> &'static str {
            "dummy"
        }
    }

    struct ScriptProvider(Result<&'static str, ()>);
    impl LlmProvider for ScriptProvider {
        fn id(&self) -> &'static str {
            "script"
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                supports_tool_call: false,
                supports_vision: false,
                supports_streaming: true,
                supports_json_mode: false,
                context_window: 8192,
                max_output: 512,
            }
        }
        fn tokenizer(&self) -> Arc<dyn Tokenizer> {
            Arc::new(DummyTokenizer)
        }
        fn chat_stream(
            &self,
            _req: ChatRequest,
        ) -> BoxFuture<'_, Result<BoxStream<'static, Result<Delta, LlmError>>, LlmError>> {
            let res = self.0;
            Box::pin(async move {
                match res {
                    Ok(text) => Ok(Box::pin(futures::stream::iter(vec![
                        Ok(Delta::Text(text.to_string())),
                        Ok(Delta::Stop(StopReason::EndTurn)),
                    ])) as BoxStream<'static, _>),
                    Err(()) => Err(LlmError::Network("offline".to_string())),
                }
            })
        }
        fn count_tokens(&self, _messages: &[Message]) -> BoxFuture<'_, usize> {
            Box::pin(async { 0 })
        }
    }

    #[tokio::test]
    async fn delegates_to_core_fallback_chain() {
        let primary = Arc::new(ScriptProvider(Err(())));
        let secondary = Arc::new(ScriptProvider(Ok("unified summary")));
        let summarizer = SessionSummarizerImpl::new(primary, Some(secondary));
        let msgs = vec![Message::user_text("fix parser bug")];
        let out = summarizer.summarize(&msgs).await.expect("summary");
        assert_eq!(out, "unified summary");

        let failing_only = SessionSummarizerImpl::new(Arc::new(ScriptProvider(Err(()))), None);
        let fallback = failing_only.summarize(&msgs).await.expect("fallback");
        assert!(fallback.starts_with("[heuristic fallback]"));
    }
}
