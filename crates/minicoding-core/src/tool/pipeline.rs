//! 统一工具执行中间件管道（Tower-like `ToolPipeline`，RFC-001 Phase 3）。
//!
//! 将工具调用前后的横切关注点抽象为可组合的 [`ToolMiddleware`] 链。
//! 业务运行时通过 [`ToolPipeline::execute_with`] 传入终端执行闭包（包含沙箱拒绝检测、
//! C-30 熔断、沙箱回退与 Hook 回调），确保任何中间件都无法绕过安全终端契约。

use crate::model::{RuntimeError, SideEffect, ToolCall, ToolResult};
use crate::provider::BoxFuture;
use crate::tool::{ToolContext, ToolRegistry};
use std::sync::Arc;

/// 穿透中间件管道的单次工具调用请求。
#[derive(Debug, Clone)]
pub struct ToolCallRequest {
    pub call: ToolCall,
    pub ctx: ToolContext,
    pub side_effect: SideEffect,
    pub metadata: serde_json::Map<String, serde_json::Value>,
}

impl ToolCallRequest {
    /// 构造工具调用请求。
    #[must_use]
    pub fn new(call: ToolCall, ctx: ToolContext, side_effect: SideEffect) -> Self {
        Self {
            call,
            ctx,
            side_effect,
            metadata: serde_json::Map::new(),
        }
    }
}

/// 管道终端执行闭包类型。
pub type ToolTerminal<'a> = Box<
    dyn FnOnce(ToolCallRequest) -> BoxFuture<'a, Result<ToolResult, RuntimeError>> + Send + 'a,
>;

/// 管道中的下一跳执行句柄（剩余中间件切片 + 终端执行函数）。
pub struct ToolNext<'a> {
    rest: &'a [Arc<dyn ToolMiddleware>],
    terminal: ToolTerminal<'a>,
}

impl<'a> ToolNext<'a> {
    /// 继续执行后续中间件；到达末尾时调用终端执行函数。
    ///
    /// # Errors
    /// 下游中间件或终端执行返回 `RuntimeError` 时透传。
    pub fn run(self, req: ToolCallRequest) -> BoxFuture<'a, Result<ToolResult, RuntimeError>> {
        if let Some((head, tail)) = self.rest.split_first() {
            let next = ToolNext {
                rest: tail,
                terminal: self.terminal,
            };
            head.handle(req, next)
        } else {
            (self.terminal)(req)
        }
    }
}

/// 工具执行中间件 trait（`dyn` 兼容）。
///
/// 中间件可在调用 `next.run(req)` 之前改写 `req.call.input` 或短路返回拒绝结果，
/// 也可在 `next.run(req)` 返回后对 `ToolResult` 执行脱敏、审计或指标打点。
pub trait ToolMiddleware: Send + Sync {
    /// 拦截并处理工具调用请求。
    fn handle<'a>(
        &'a self,
        req: ToolCallRequest,
        next: ToolNext<'a>,
    ) -> BoxFuture<'a, Result<ToolResult, RuntimeError>>;
}

/// 可组合的工具执行管道。
#[derive(Default, Clone)]
pub struct ToolPipeline {
    middlewares: Vec<Arc<dyn ToolMiddleware>>,
}

impl std::fmt::Debug for ToolPipeline {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolPipeline")
            .field("middleware_count", &self.middlewares.len())
            .finish()
    }
}

impl ToolPipeline {
    /// 创建空管道。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 按注册顺序追加中间件（先注册者在外层先执行）。
    #[must_use]
    pub fn with_middleware(mut self, mw: Arc<dyn ToolMiddleware>) -> Self {
        self.middlewares.push(mw);
        self
    }

    /// 返回已注册中间件数量。
    #[must_use]
    pub fn len(&self) -> usize {
        self.middlewares.len()
    }

    /// 管道是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.middlewares.is_empty()
    }

    /// 驱动单次工具调用请求穿过全部中间件，并在终端执行自定义闭包 `terminal`。
    ///
    /// # Errors
    /// 任一中间件或终端闭包返回 `RuntimeError` 时向上传播。
    pub async fn execute_with<'a, F>(
        &'a self,
        req: ToolCallRequest,
        terminal: F,
    ) -> Result<ToolResult, RuntimeError>
    where
        F: FnOnce(ToolCallRequest) -> BoxFuture<'a, Result<ToolResult, RuntimeError>> + Send + 'a,
    {
        if self.middlewares.is_empty() {
            return terminal(req).await;
        }
        let next = ToolNext {
            rest: &self.middlewares,
            terminal: Box::new(terminal),
        };
        next.run(req).await
    }

    /// 驱动单次工具调用请求穿过全部中间件并默认派发至 `registry`。
    ///
    /// # Errors
    /// 任一中间件返回致命 `RuntimeError` 时向上传播。
    pub async fn execute(
        &self,
        req: ToolCallRequest,
        registry: &ToolRegistry,
    ) -> Result<ToolResult, RuntimeError> {
        self.execute_with(req, move |r| {
            Box::pin(async move {
                match registry.dispatch(&r.call, &r.ctx).await {
                    Ok(res) => Ok(res),
                    Err(e) => Ok(ToolResult::err_text(format!("tool error: {e}"))),
                }
            })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use crate::model::{ToolContent, ToolError, ToolSchema};
    use crate::tool::Tool;
    use camino::Utf8PathBuf;

    struct EchoTool;
    impl Tool for EchoTool {
        fn name(&self) -> &'static str {
            "test.echo"
        }
        fn schema(&self) -> &ToolSchema {
            static SCHEMA: std::sync::OnceLock<ToolSchema> = std::sync::OnceLock::new();
            SCHEMA.get_or_init(|| ToolSchema {
                name: "test.echo".into(),
                description: "echo".into(),
                input_schema: serde_json::json!({"type": "object"}),
            })
        }
        fn side_effect(&self) -> SideEffect {
            SideEffect::None
        }
        fn execute(
            &self,
            input: serde_json::Value,
            _ctx: &ToolContext,
        ) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
            Box::pin(async move {
                let text = input
                    .get("msg")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                Ok(ToolResult::ok_text(text))
            })
        }
    }

    struct PrefixMiddleware(&'static str);
    impl ToolMiddleware for PrefixMiddleware {
        fn handle<'a>(
            &'a self,
            mut req: ToolCallRequest,
            next: ToolNext<'a>,
        ) -> BoxFuture<'a, Result<ToolResult, RuntimeError>> {
            Box::pin(async move {
                if let Some(obj) = req.call.input.as_object_mut() {
                    let cur = obj
                        .get("msg")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    obj.insert("msg".into(), serde_json::json!(format!("{}{cur}", self.0)));
                }
                next.run(req).await
            })
        }
    }

    struct DenyMiddleware;
    impl ToolMiddleware for DenyMiddleware {
        fn handle<'a>(
            &'a self,
            _req: ToolCallRequest,
            _next: ToolNext<'a>,
        ) -> BoxFuture<'a, Result<ToolResult, RuntimeError>> {
            Box::pin(async move { Ok(ToolResult::err_text("blocked by middleware")) })
        }
    }

    #[tokio::test]
    async fn pipeline_runs_middlewares_in_order_and_supports_short_circuit() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(EchoTool));
        let ctx = ToolContext::new(Utf8PathBuf::from("."), "s1".into());
        let call = ToolCall {
            id: "c1".into(),
            name: "test.echo".into(),
            input: serde_json::json!({"msg": "body"}),
        };

        let pipe = ToolPipeline::new()
            .with_middleware(Arc::new(PrefixMiddleware("A:")))
            .with_middleware(Arc::new(PrefixMiddleware("B:")));
        let res = pipe
            .execute(
                ToolCallRequest::new(call.clone(), ctx.clone(), SideEffect::None),
                &reg,
            )
            .await
            .unwrap();
        assert!(!res.is_error);
        assert!(matches!(res.content, ToolContent::Text(ref t) if t == "B:A:body"));

        let deny_pipe = ToolPipeline::new()
            .with_middleware(Arc::new(DenyMiddleware))
            .with_middleware(Arc::new(PrefixMiddleware("A:")));
        let denied = deny_pipe
            .execute(ToolCallRequest::new(call, ctx, SideEffect::None), &reg)
            .await
            .unwrap();
        assert!(denied.is_error);
    }

    #[tokio::test]
    async fn execute_with_preserves_custom_terminal_through_middlewares() {
        let ctx = ToolContext::new(Utf8PathBuf::from("."), "s1".into());
        let call = ToolCall {
            id: "c1".into(),
            name: "test.echo".into(),
            input: serde_json::json!({"msg": "core"}),
        };
        let pipe = ToolPipeline::new().with_middleware(Arc::new(PrefixMiddleware("MW:")));
        let res = pipe
            .execute_with(
                ToolCallRequest::new(call, ctx, SideEffect::Command),
                |req| {
                    Box::pin(async move {
                        let msg = req.call.input["msg"].as_str().unwrap_or("");
                        Ok(ToolResult::ok_text(format!("terminal:{msg}")))
                    })
                },
            )
            .await
            .unwrap();
        assert!(matches!(res.content, ToolContent::Text(ref t) if t == "terminal:MW:core"));
    }
}
