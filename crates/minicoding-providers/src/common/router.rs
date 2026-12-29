//! 角色化多模型路由与自动故障转移（`ModelRole` + `FallbackProvider` + `RoleRouter`）。
//!
//! 解决长程自治任务遇到单网关 402 余额耗尽、429 持续限流或 5xx 宕机导致中断的问题：
//! - [`ModelRole`]：将模型按职责分为 `Default` / `Planner` / `FastSearch` / `Summarizer` / `Reviewer`；
//! - [`FallbackProvider`]：包裹有序的备选 `LlmProvider` 列表，遇 402/429/5xx/网络/超时故障时
//!   将故障后端置入冷却窗口并自动无缝切换至下一可用备选；若全部处于冷却态则按序兜底探测；
//! - [`RoleRouter`]：维护 `ModelRole -> Arc<dyn LlmProvider>` 映射，未显式配置的角色回退到 `Default`。

use futures::StreamExt;
use minicoding_core::config::ModelRole;
use minicoding_core::model::{LlmError, Message};
use minicoding_core::provider::{
    BoxFuture, BoxStream, Capabilities, ChatRequest, Delta, LlmProvider, Tokenizer,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 故障转移冷却配置。
#[derive(Debug, Clone, Copy)]
pub struct FallbackConfig {
    /// 单个后端触发可重试故障后的冷却时长（默认 60s）。
    pub cooldown: Duration,
}

impl Default for FallbackConfig {
    fn default() -> Self {
        Self {
            cooldown: Duration::from_secs(60),
        }
    }
}

/// 多后端自动故障转移装饰器（实现 `LlmProvider`）。
pub struct FallbackProvider {
    id: String,
    backends: Vec<Arc<dyn LlmProvider>>,
    cooldowns: Mutex<Vec<Option<Instant>>>,
    config: FallbackConfig,
}

impl FallbackProvider {
    /// 使用有序后端列表构造故障转移 provider（首位为主模型，其余为备选链）。
    ///
    /// # Errors
    /// 当 `backends` 为空时返回 `LlmError::NotConfigured`。
    pub fn new(
        id: impl Into<String>,
        backends: Vec<Arc<dyn LlmProvider>>,
        config: FallbackConfig,
    ) -> Result<Self, LlmError> {
        if backends.is_empty() {
            return Err(LlmError::NotConfigured);
        }
        let len = backends.len();
        Ok(Self {
            id: id.into(),
            backends,
            cooldowns: Mutex::new(vec![None; len]),
            config,
        })
    }

    /// 判定错误是否应触发备选故障转移：覆盖所有可重试错误以及 HTTP 402 余额/配额耗尽。
    fn is_retryable_failover(err: &LlmError) -> bool {
        err.is_retryable() || matches!(err, LlmError::Client { status: 402, .. })
    }

    fn candidate_order(&self, now: Instant) -> Vec<usize> {
        let guard = self
            .cooldowns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut healthy = Vec::with_capacity(self.backends.len());
        let mut cooling = Vec::new();
        for (idx, until) in guard.iter().enumerate() {
            if until.is_some_and(|u| u > now) {
                cooling.push(idx);
            } else {
                healthy.push(idx);
            }
        }
        healthy.extend(cooling);
        healthy
    }

    fn mark_cooldown(&self, idx: usize, until: Instant) {
        let mut guard = self
            .cooldowns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(slot) = guard.get_mut(idx) {
            *slot = Some(until);
        }
    }

    fn clear_cooldown(&self, idx: usize) {
        let mut guard = self
            .cooldowns
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(slot) = guard.get_mut(idx) {
            *slot = None;
        }
    }
}

impl LlmProvider for FallbackProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn capabilities(&self) -> Capabilities {
        self.backends[0].capabilities()
    }

    fn tokenizer(&self) -> Arc<dyn Tokenizer> {
        self.backends[0].tokenizer()
    }

    fn chat_stream(
        &self,
        req: ChatRequest,
    ) -> BoxFuture<'_, Result<BoxStream<'static, Result<Delta, LlmError>>, LlmError>> {
        Box::pin(async move {
            let order = self.candidate_order(Instant::now());
            let total = order.len();
            let mut req_slot = Some(req);
            let mut last_err: Option<LlmError> = None;

            for (pos, idx) in order.into_iter().enumerate() {
                let backend = &self.backends[idx];
                let Some(mut candidate_req) = (if pos + 1 == total {
                    req_slot.take()
                } else {
                    req_slot.clone()
                }) else {
                    break;
                };
                // 故障转移至备选 backend 时清空主模型名覆盖，让备选 backend 使用自身配置的模型
                // （避免将主模型名发往不支持该模型 ID 的备用 OpenAI 兼容网关引发 400）。
                if idx != 0 {
                    candidate_req.params.model.clear();
                }
                // 探测流式首帧错误（如 OpenAI 兼容网关流内 error / Responses API response.failed），
                // 确保 HTTP 200 后的立即流内故障也能触发冷却并切换至备选后端。
                let probed = match backend.chat_stream(candidate_req).await {
                    Ok(mut stream) => match stream.next().await {
                        None => Ok(Box::pin(futures::stream::empty()) as BoxStream<'static, _>),
                        Some(Ok(first_delta)) => Ok(Box::pin(
                            futures::stream::once(std::future::ready(Ok(first_delta)))
                                .chain(stream),
                        )
                            as BoxStream<'static, _>),
                        Some(Err(first_err)) => Err(first_err),
                    },
                    Err(e) => Err(e),
                };
                match probed {
                    Ok(stream) => {
                        self.clear_cooldown(idx);
                        return Ok(stream);
                    }
                    Err(e) if Self::is_retryable_failover(&e) => {
                        let until = Instant::now() + self.config.cooldown;
                        self.mark_cooldown(idx, until);
                        tracing::warn!(
                            fallback_group = %self.id,
                            failed_backend = backend.id(),
                            error = %e,
                            "provider failed with retryable error; failing over to next candidate"
                        );
                        last_err = Some(e);
                    }
                    Err(e) => return Err(e),
                }
            }

            Err(last_err.unwrap_or(LlmError::NotConfigured))
        })
    }

    fn count_tokens(&self, messages: &[Message]) -> BoxFuture<'_, usize> {
        self.backends[0].count_tokens(messages)
    }

    fn supports_remote_compaction(&self) -> bool {
        self.backends[0].supports_remote_compaction()
    }
}

/// 角色化模型路由器（按 [`ModelRole`] 解析对应 `LlmProvider`，未配置角色自动回退至 `Default`）。
#[derive(Clone)]
pub struct RoleRouter {
    default_provider: Arc<dyn LlmProvider>,
    roles: HashMap<ModelRole, Arc<dyn LlmProvider>>,
}

impl RoleRouter {
    /// 以默认主 provider 构造路由器。
    #[must_use]
    pub fn new(default_provider: Arc<dyn LlmProvider>) -> Self {
        Self {
            default_provider,
            roles: HashMap::new(),
        }
    }

    /// 为指定职责角色绑定专用 provider（如将 `Summarizer` / `FastSearch` 绑定到低延迟小模型或故障转移组）。
    #[must_use]
    pub fn with_role(mut self, role: ModelRole, provider: Arc<dyn LlmProvider>) -> Self {
        self.roles.insert(role, provider);
        self
    }

    /// 查询是否显式配置了给定角色的专用 provider（未配置返回 `None`）。
    #[must_use]
    pub fn get_role(&self, role: ModelRole) -> Option<Arc<dyn LlmProvider>> {
        self.roles.get(&role).cloned()
    }

    /// 解析给定角色对应的 provider；未显式配置时返回默认 provider。
    #[must_use]
    pub fn resolve(&self, role: ModelRole) -> Arc<dyn LlmProvider> {
        self.roles
            .get(&role)
            .cloned()
            .unwrap_or_else(|| Arc::clone(&self.default_provider))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use futures::StreamExt;
    use minicoding_core::model::StopReason;

    struct StubTokenizer;

    impl Tokenizer for StubTokenizer {
        fn count(&self, text: &str) -> usize {
            text.len() / 4
        }
        fn count_messages(&self, msgs: &[Message]) -> usize {
            msgs.iter().map(|m| self.count(&m.text())).sum()
        }
        fn id(&self) -> &'static str {
            "stub"
        }
    }

    struct StubProvider {
        id: &'static str,
        fail: bool,
    }

    impl LlmProvider for StubProvider {
        fn id(&self) -> &str {
            self.id
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                supports_tool_call: true,
                supports_vision: false,
                supports_streaming: true,
                supports_json_mode: false,
                context_window: 128_000,
                max_output: 4096,
            }
        }
        fn tokenizer(&self) -> Arc<dyn Tokenizer> {
            Arc::new(StubTokenizer)
        }
        fn chat_stream(
            &self,
            req: ChatRequest,
        ) -> BoxFuture<'_, Result<BoxStream<'static, Result<Delta, LlmError>>, LlmError>> {
            let fail = self.fail;
            let id = self.id;
            Box::pin(async move {
                if fail {
                    return Err(LlmError::RateLimited {
                        retry_after_ms: None,
                    });
                }
                let model_tag = if req.params.model.is_empty() {
                    "backend-default".to_string()
                } else {
                    req.params.model
                };
                let s = futures::stream::iter(vec![
                    Ok(Delta::Text(format!("from-{id}:{model_tag}"))),
                    Ok(Delta::Stop(StopReason::EndTurn)),
                ]);
                Ok(Box::pin(s) as BoxStream<'static, _>)
            })
        }
        fn count_tokens(&self, _messages: &[Message]) -> BoxFuture<'_, usize> {
            Box::pin(async { 0 })
        }
    }

    #[tokio::test]
    async fn fallback_switches_to_secondary_on_rate_limit() {
        let primary: Arc<dyn LlmProvider> = Arc::new(StubProvider {
            id: "primary",
            fail: true,
        });
        let secondary: Arc<dyn LlmProvider> = Arc::new(StubProvider {
            id: "secondary",
            fail: false,
        });
        let fb = FallbackProvider::new(
            "pool",
            vec![primary, secondary],
            FallbackConfig {
                cooldown: Duration::from_secs(30),
            },
        )
        .expect("new");

        let req = ChatRequest {
            system: String::new(),
            messages: vec![Message::user_text("hi")],
            tools: Vec::new(),
            params: minicoding_core::provider::GenerationParams {
                model: "test".into(),
                temperature: None,
                top_p: None,
                max_output_tokens: None,
                stop: Vec::new(),
                seed: None,
                thinking_budget_tokens: None,
                cache_key: None,
            },
        };
        let mut stream = fb.chat_stream(req).await.expect("failover ok");
        let first = stream.next().await.unwrap().unwrap();
        assert!(
            matches!(first, Delta::Text(t) if t == "from-secondary:backend-default"),
            "failover to secondary must clear primary model override so backend uses its own model"
        );
    }

    #[test]
    fn role_router_falls_back_to_default() {
        let def: Arc<dyn LlmProvider> = Arc::new(StubProvider {
            id: "main",
            fail: false,
        });
        let fast: Arc<dyn LlmProvider> = Arc::new(StubProvider {
            id: "mini",
            fail: false,
        });
        let router = RoleRouter::new(def).with_role(ModelRole::FastSearch, fast);
        assert_eq!(router.resolve(ModelRole::FastSearch).id(), "mini");
        assert_eq!(router.resolve(ModelRole::Planner).id(), "main");
    }

    #[test]
    fn failover_predicate_covers_402_but_not_400() {
        assert!(FallbackProvider::is_retryable_failover(&LlmError::Client {
            status: 402,
            body: "insufficient credits".into(),
        }));
        assert!(!FallbackProvider::is_retryable_failover(
            &LlmError::Client {
                status: 400,
                body: "bad request".into(),
            }
        ));
    }
}
