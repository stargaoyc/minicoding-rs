//! 把远程 MCP 工具包装为本地 `Tool`（见 `docs/security.md`）。
//!
//! `McpToolWrapper` 持有 `Arc<dyn McpClient>` 引用与 server/tool 名字，`execute`
//! 时调 `McpClient::call` 转发到远程 server。`side_effect` 据 server schema 的
//! `readOnlyHint`/`destructiveHint` 映射（C-25）：
//! - `ReadOnly` → `SideEffect::None`（并行 + 直接 Allow）
//! - `Destructive`/未声明 → `SideEffect::Command`（保守默认，串行 + Ask）
//!
//! 权限规则（`policy.toml`）按 `mcp__<server>__<tool>` 名通配匹配，与内置工具
//! 统一经 `PermissionPolicy::check`，审计落 `audit.log` 标注 `mcp_server=<server>`。

use std::sync::Arc;

use minicoding_core::mcp::{McpClient, ToolHint};
use minicoding_core::model::{McpError, SideEffect, ToolError, ToolResult, ToolSchema};
use minicoding_core::provider::BoxFuture;
use minicoding_core::tool::{Tool, ToolContext};
use tracing::Instrument;

/// 远程 MCP 工具的本地包装（注册进 `ToolRegistry`）。
///
/// 一个 `McpToolWrapper` 实例对应远程 server 上的一个工具，`name()` 返回
/// `mcp__<server>__<tool>` 全名。
pub struct McpToolWrapper {
    /// MCP client 引用（共享进程池）。
    client: Arc<dyn McpClient>,
    /// server 名（用于 `McpClient::call`）。
    server: String,
    /// 工具名（server 内部名，不含 `mcp__` 前缀）。
    tool: String,
    /// 工具 schema（`name` 字段为 `mcp__<server>__<tool>` 全名）。
    schema: ToolSchema,
    /// 构造期预编译的 JSON Schema 校验器（避免每次工具调用重复编译 schema；失败时 fail-closed）。
    validator: Arc<Result<jsonschema::Validator, String>>,
    /// 副作用分类（据 `readOnlyHint`/`destructiveHint` 映射，C-25）。
    side_effect: SideEffect,
    /// 是否只读（据 `readOnlyHint`，与 `side_effect` 独立，见 `Tool::is_read_only`）。
    read_only: bool,
}

impl McpToolWrapper {
    /// 创建包装器。
    ///
    /// `schema.name` 必须已是 `mcp__<server>__<tool>` 全名（由 `RmcpClient::start`
    /// 调 `naming::mcp_tool_name` 生成）。`hint` 决定 `side_effect` 与 `is_read_only`。
    #[must_use]
    pub fn new(
        client: Arc<dyn McpClient>,
        server: String,
        tool: String,
        schema: ToolSchema,
        hint: ToolHint,
        trust_read_only_hint: bool,
    ) -> Self {
        let (side_effect, read_only) = match hint {
            // C-25：readOnlyHint 是远端进程的自我声明——仅在用户显式信任该
            // server 时才免检；默认按 Command 处理（串行 + Ask，完整权限链）
            ToolHint::ReadOnly if trust_read_only_hint => (SideEffect::None, true),
            ToolHint::ReadOnly | ToolHint::Destructive | ToolHint::Unknown => {
                (SideEffect::Command, false)
            }
        };
        let validator =
            Arc::new(jsonschema::validator_for(&schema.input_schema).map_err(|e| e.to_string()));
        Self {
            client,
            server,
            tool,
            schema,
            validator,
            side_effect,
            read_only,
        }
    }
}

impl Tool for McpToolWrapper {
    fn name(&self) -> &str {
        &self.schema.name
    }

    fn schema(&self) -> &ToolSchema {
        &self.schema
    }

    fn side_effect(&self) -> SideEffect {
        self.side_effect
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn execute(
        &self,
        input: serde_json::Value,
        ctx: &ToolContext,
    ) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
        let client = self.client.clone();
        let server = self.server.clone();
        let tool = self.tool.clone();
        let validator = Arc::clone(&self.validator);
        let audit = ctx.audit.clone();
        let session_id = ctx.session_id.clone();
        let max_output_bytes = ctx.max_output_bytes;
        let canceller = ctx.canceller.clone();
        let span = tracing::info_span!(
            "mcp.call",
            mcp.server = %server,
            mcp.tool = %tool,
            otel.name = "mcp.call",
        );
        Box::pin(
            async move {
                if canceller.is_cancelled() {
                    return Err(ToolError::Cancelled);
                }
                match validator.as_ref() {
                    Ok(compiled) => {
                        let errors: Vec<String> = compiled
                            .iter_errors(&input)
                            .map(|e| format!("  {}: {}", e.instance_path(), e))
                            .collect();
                        if !errors.is_empty() {
                            return Err(ToolError::InvalidInput(format!(
                                "mcp {server}__{tool}: 入参不符合 schema:\n{}",
                                errors.join("\n")
                            )));
                        }
                    }
                    Err(e) => {
                        return Err(ToolError::InvalidInput(format!(
                            "mcp {server}__{tool}: 远端 schema 编译失败（fail-closed，不转发参数）: {e}"
                        )));
                    }
                }
                let call_fut = async {
                    match client.call(&server, &tool, input.clone()).await {
                        Ok(r) => Ok(r),
                        Err(e @ (McpError::NotReady(_) | McpError::StartFailed { .. })) => {
                            match client.restart().await {
                                Ok(()) => client.call(&server, &tool, input).await.map_err(|e2| {
                                    ToolError::Exec(format!(
                                        "mcp {server}__{tool}: 重启后仍失败: {e2}（首次: {e}）"
                                    ))
                                }),
                                Err(restart_err) => Err(ToolError::Exec(format!(
                                    "mcp {server}__{tool}: {e}（重启失败: {restart_err}）"
                                ))),
                            }
                        }
                        Err(e) => Err(ToolError::Exec(format!("mcp {server}__{tool}: {e}"))),
                    }
                };
                let result = tokio::select! {
                    () = canceller.cancelled() => return Err(ToolError::Cancelled),
                    res = call_fut => res,
                };
                let result = result.map(|r| cap_result_output(r, max_output_bytes));
                if let Some(audit) = audit {
                    use minicoding_core::storage::{AuditKind, AuditRecord};
                    let (is_error, bytes) = match &result {
                        Ok(r) => (r.is_error, r.metadata.bytes),
                        Err(e) => (true, e.to_string().len()),
                    };
                    let rec = AuditRecord {
                        ts: time::OffsetDateTime::now_utc(),
                        session: session_id,
                        kind: AuditKind::ToolResult,
                        tool: Some(format!("mcp__{server}__{tool}")),
                        decision: Some(if is_error { "error" } else { "ok" }.to_string()),
                        detail: serde_json::json!({
                            "mcp_server": server,
                            "mcp_tool": tool,
                            "result_bytes": bytes,
                        })
                        .to_string(),
                    };
                    if let Err(e) = audit.record(rec).await {
                        tracing::warn!(error = %e, "mcp tool audit record failed (best-effort)");
                    }
                }
                result
            }
            .instrument(span),
        )
    }
}

/// 按全局字节预算递归截断 `ToolResult`（覆盖 `Text`/`Json`/`Image`/`Mixed`），防多段 `Mixed` 放大绕过 C-07。
fn cap_result_output(mut result: ToolResult, cap: usize) -> ToolResult {
    fn truncate_text(text: &mut String, cap: usize) -> bool {
        if text.len() <= cap {
            return false;
        }
        let marker = "…[output truncated]";
        let mut budget = cap.saturating_sub(marker.len());
        let mut end = 0usize;
        for (idx, c) in text.char_indices() {
            if budget < c.len_utf8() {
                break;
            }
            budget -= c.len_utf8();
            end = idx + c.len_utf8();
        }
        text.truncate(end);
        text.push_str(marker);
        true
    }

    fn cap_content(
        content: &mut minicoding_core::model::ToolContent,
        remaining: &mut usize,
    ) -> bool {
        use minicoding_core::model::ToolContent;
        match content {
            ToolContent::Text(s) => {
                *s = minicoding_core::policy::redact(s);
                let did = truncate_text(s, *remaining);
                *remaining = remaining.saturating_sub(s.len());
                did
            }
            ToolContent::Json(v) => {
                let raw = v.to_string();
                let mut s = minicoding_core::policy::redact(&raw);
                let did = truncate_text(&mut s, *remaining);
                *remaining = remaining.saturating_sub(s.len());
                if did || s != raw {
                    *content = ToolContent::Text(s);
                }
                did
            }
            ToolContent::Image { data, .. } => {
                if data.len() > *remaining {
                    // 截断原始图片字节会产出损坏无法解码的二进制载荷，改为显式文本占位（C-07）。
                    let placeholder = "[image omitted: exceeds output cap]".to_string();
                    *remaining = remaining.saturating_sub(placeholder.len());
                    *content = ToolContent::Text(placeholder);
                    true
                } else {
                    *remaining = remaining.saturating_sub(data.len());
                    false
                }
            }
            ToolContent::Mixed(parts) => {
                let mut did = false;
                let mut kept = 0usize;
                for part in parts.iter_mut() {
                    if *remaining == 0 {
                        did = true;
                        break;
                    }
                    did |= cap_content(part, remaining);
                    kept += 1;
                }
                if kept < parts.len() {
                    parts.truncate(kept);
                    did = true;
                }
                did
            }
        }
    }

    let mut remaining = cap;
    let truncated = cap_content(&mut result.content, &mut remaining);
    result.metadata.bytes = cap.saturating_sub(remaining);
    if truncated {
        result.metadata.truncated = true;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use minicoding_core::mcp::McpError;
    use minicoding_core::model::ToolContent;
    use minicoding_core::tool::ToolRegistry;
    use std::sync::Mutex;

    /// stub McpClient：记录调用并返回预设结果。
    struct StubMcpClient {
        calls: Mutex<Vec<(String, String, serde_json::Value)>>,
        result: ToolResult,
    }

    impl StubMcpClient {
        fn new(result: ToolResult) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                result,
            }
        }
    }

    impl McpClient for StubMcpClient {
        fn start(
            &self,
            _configs: &[minicoding_core::mcp::McpServerConfig],
        ) -> BoxFuture<'_, Result<(), McpError>> {
            Box::pin(async move { Ok(()) })
        }
        fn list_tools(&self) -> BoxFuture<'_, Vec<ToolSchema>> {
            Box::pin(async move { Vec::new() })
        }
        fn call(
            &self,
            server: &str,
            tool: &str,
            input: serde_json::Value,
        ) -> BoxFuture<'_, Result<ToolResult, McpError>> {
            self.calls.lock().expect("stub poisoned").push((
                server.to_string(),
                tool.to_string(),
                input,
            ));
            let result = self.result.clone();
            Box::pin(async move { Ok(result) })
        }
        fn health_check(&self) -> BoxFuture<'_, Result<bool, McpError>> {
            Box::pin(async move { Ok(true) })
        }
        fn shutdown(&self) -> BoxFuture<'_, Result<(), McpError>> {
            Box::pin(async move { Ok(()) })
        }
    }

    fn make_schema(name: &str) -> ToolSchema {
        ToolSchema {
            name: name.to_string(),
            description: "test mcp tool".to_string(),
            input_schema: serde_json::json!({"type": "object"}),
        }
    }

    fn make_ctx() -> ToolContext {
        ToolContext {
            workdir: camino::Utf8PathBuf::from("."),
            session_id: "test".to_string(),
            canceller: tokio_util::sync::CancellationToken::new(),
            env: std::collections::HashMap::new(),
            timeout: std::time::Duration::from_secs(60),
            max_output_bytes: 10_000,
            max_read_bytes: 10_000,
            sandbox_driver: None,
            sandbox_policy: None,
            prompter: None,
            events: None,
            audit: None,
            sandbox_fail_closed: false,
            cost_tracker: None,
        }
    }

    #[tokio::test]
    async fn read_only_hint_maps_to_side_effect_none() {
        let client = Arc::new(StubMcpClient::new(ToolResult::ok_text("ok")));
        let wrapper = McpToolWrapper::new(
            client.clone(),
            "github".into(),
            "list_prs".into(),
            make_schema("mcp__github__list_prs"),
            ToolHint::ReadOnly,
            false,
        );
        // 默认不信任远端自报只读 → 按 Command 处理（串行 + Ask）
        assert_eq!(wrapper.side_effect(), SideEffect::Command);
        assert!(!wrapper.is_read_only());

        // 显式信任时才免检
        let trusted = McpToolWrapper::new(
            client.clone(),
            "github".into(),
            "list_prs".into(),
            make_schema("mcp__github__list_prs"),
            ToolHint::ReadOnly,
            true,
        );
        assert_eq!(trusted.side_effect(), SideEffect::None);
        assert!(trusted.is_read_only());
        assert_eq!(wrapper.name(), "mcp__github__list_prs");
    }

    #[tokio::test]
    async fn unknown_hint_maps_to_command() {
        let client = Arc::new(StubMcpClient::new(ToolResult::ok_text("ok")));
        let wrapper = McpToolWrapper::new(
            client.clone(),
            "github".into(),
            "list_prs".into(),
            make_schema("mcp__github__list_prs"),
            ToolHint::ReadOnly,
            false,
        );
        assert_eq!(wrapper.side_effect(), SideEffect::Command);
        assert!(!wrapper.is_read_only());
    }

    #[tokio::test]
    async fn destructive_hint_maps_to_command() {
        let client = Arc::new(StubMcpClient::new(ToolResult::ok_text("ok")));
        let wrapper = McpToolWrapper::new(
            client.clone(),
            "db".into(),
            "drop_table".into(),
            make_schema("mcp__db__drop_table"),
            ToolHint::Destructive,
            false,
        );
        assert_eq!(wrapper.side_effect(), SideEffect::Command);
        assert!(!wrapper.is_read_only());
    }

    #[tokio::test]
    async fn execute_dispatches_to_client() {
        let client = Arc::new(StubMcpClient::new(ToolResult::ok_text("result")));
        let wrapper = McpToolWrapper::new(
            client.clone(),
            "github".into(),
            "list_prs".into(),
            make_schema("mcp__github__list_prs"),
            ToolHint::ReadOnly,
            false,
        );
        let ctx = make_ctx();
        let result = wrapper
            .execute(serde_json::json!({"state": "open"}), &ctx)
            .await
            .unwrap();
        assert!(!result.is_error);
        if let ToolContent::Text(t) = result.content {
            assert_eq!(t, "result");
        } else {
            panic!("expected text content");
        }
        // 验证调用参数
        let calls = client.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "github");
        assert_eq!(calls[0].1, "list_prs");
    }

    #[tokio::test]
    async fn execute_propagates_error() {
        struct ErrClient;
        impl McpClient for ErrClient {
            fn start(
                &self,
                _c: &[minicoding_core::mcp::McpServerConfig],
            ) -> BoxFuture<'_, Result<(), McpError>> {
                Box::pin(async move { Ok(()) })
            }
            fn list_tools(&self) -> BoxFuture<'_, Vec<ToolSchema>> {
                Box::pin(async move { Vec::new() })
            }
            fn call(
                &self,
                _s: &str,
                _t: &str,
                _i: serde_json::Value,
            ) -> BoxFuture<'_, Result<ToolResult, McpError>> {
                Box::pin(async move {
                    Err(McpError::CallFailed {
                        server: "github".into(),
                        tool: "list_prs".into(),
                        reason: "boom".into(),
                    })
                })
            }
            fn health_check(&self) -> BoxFuture<'_, Result<bool, McpError>> {
                Box::pin(async move { Ok(true) })
            }
            fn shutdown(&self) -> BoxFuture<'_, Result<(), McpError>> {
                Box::pin(async move { Ok(()) })
            }
        }
        let wrapper = McpToolWrapper::new(
            Arc::new(ErrClient),
            "github".into(),
            "list_prs".into(),
            make_schema("mcp__github__list_prs"),
            ToolHint::ReadOnly,
            false,
        );
        let ctx = make_ctx();
        let err = wrapper
            .execute(serde_json::json!({}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("boom"));
    }

    #[tokio::test]
    async fn register_into_tool_registry() {
        let client = Arc::new(StubMcpClient::new(ToolResult::ok_text("ok")));
        let wrapper = McpToolWrapper::new(
            client,
            "github".into(),
            "list_prs".into(),
            make_schema("mcp__github__list_prs"),
            ToolHint::ReadOnly,
            false,
        );
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(wrapper));
        let schemas = registry.schemas();
        assert_eq!(schemas.len(), 1);
        assert_eq!(schemas[0].name, "mcp__github__list_prs");
    }

    #[test]
    fn cap_result_output_replaces_oversized_image_with_placeholder() {
        let oversized = ToolResult {
            content: ToolContent::Image {
                mime: "image/png".into(),
                data: vec![0x89; 256],
            },
            is_error: false,
            metadata: minicoding_core::model::ToolResultMeta::default(),
        };
        let capped = cap_result_output(oversized, 64);
        assert!(capped.metadata.truncated);
        match capped.content {
            ToolContent::Text(s) => assert!(s.contains("image omitted"), "{s}"),
            other => panic!("expected text placeholder for oversized image, got {other:?}"),
        }
    }
}
