//! Post-Edit 自动诊断中间件（`LspDiagnosticsMiddleware`，RFC-0003 Stage 5）。
//!
//! 挂载在 `ToolPipeline` 中：当 `fs.edit` / `fs.write` / `fs.multiedit` 成功完成后，
//! 通知 [`LspClientManager`] 同步文件变更并在短窗口内（默认 400ms）收集新增错误/警告，
//! 以 `<lsp_diagnostics>` 块附在工具输出尾部，使模型能在单轮内立即察觉并自修类型/语法错误。
//! 若当前环境未安装对应语言服务器，则静默透传原结果（零报错、零副作用）。

use super::manager::{LspClientManager, format_diagnostics};
use crate::util::resolve_path;
use minicoding_core::model::{RuntimeError, ToolContent, ToolResult};
use minicoding_core::provider::BoxFuture;
use minicoding_core::tool::{ToolCallRequest, ToolMiddleware, ToolNext};
use std::sync::Arc;
use std::time::Duration;

const DEFAULT_DIAG_WAIT: Duration = Duration::from_millis(400);
const MAX_INLINE_DIAGS: usize = 20;

/// 改后自动回灌 LSP 编译诊断的 `ToolMiddleware`。
pub struct LspDiagnosticsMiddleware {
    manager: Arc<LspClientManager>,
    wait: Duration,
}

impl std::fmt::Debug for LspDiagnosticsMiddleware {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LspDiagnosticsMiddleware")
            .field("wait_ms", &self.wait.as_millis())
            .finish_non_exhaustive()
    }
}

impl LspDiagnosticsMiddleware {
    /// 构造默认 Post-Edit LSP 诊断中间件。
    #[must_use]
    pub fn new(manager: Arc<LspClientManager>) -> Self {
        Self {
            manager,
            wait: DEFAULT_DIAG_WAIT,
        }
    }
}

impl ToolMiddleware for LspDiagnosticsMiddleware {
    fn handle<'a>(
        &'a self,
        req: ToolCallRequest,
        next: ToolNext<'a>,
    ) -> BoxFuture<'a, Result<ToolResult, RuntimeError>> {
        let tool_name = req.call.name.clone();
        let raw_path = req
            .call
            .input
            .get("path")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string);
        let workdir = req.ctx.workdir.clone();
        Box::pin(async move {
            let mut result = next.run(req).await?;
            if result.is_error
                || result.metadata.sandbox_denied.is_some()
                || !matches!(tool_name.as_str(), "fs.edit" | "fs.write" | "fs.multiedit")
            {
                return Ok(result);
            }
            let Some(path_str) = raw_path else {
                return Ok(result);
            };
            let Ok(resolved) = resolve_path(&workdir, &path_str) else {
                return Ok(result);
            };
            let diags = self
                .manager
                .diagnostics_for_file(&workdir, &resolved, self.wait)
                .await;
            let errors_and_warnings: Vec<_> = diags
                .into_iter()
                .filter(|d| matches!(d.severity, "error" | "warning"))
                .collect();
            if errors_and_warnings.is_empty() {
                return Ok(result);
            }
            let summary = format_diagnostics(&errors_and_warnings, MAX_INLINE_DIAGS);
            // C-04 / C-05：诊断文本经脱敏并大小写不敏感转义闭合边界标签，防止宏展开泄漏凭证或伪造闭合标签。
            let redacted = minicoding_core::policy::redact(&summary);
            let safe_summary =
                minicoding_core::util::escape_closing_tag_ci(&redacted, "</lsp_diagnostics>");
            let safe_path = minicoding_core::util::sanitize_xml_attr(&path_str);
            let block = format!(
                "\n\n<lsp_diagnostics path=\"{safe_path}\">\n{safe_summary}</lsp_diagnostics>"
            );
            if let ToolContent::Text(ref mut text) = result.content {
                text.push_str(&block);
            }
            Ok(result)
        })
    }
}
