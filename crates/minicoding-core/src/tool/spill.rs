//! 大工具输出落盘中间件（`ToolOutputSpillMiddleware`）与会话沙箱回读工具（[`SpillRead`]）。
//!
//! 当工具返回的文本超过阈值（默认 32 KiB）时，通过 [`crate::util::fs_private::write_private`]
//! 以 `0600` 权限将完整内容落盘至 `~/.minicoding/tmp/<session>/<call_id>.log`，
//! 并在上下文内返回头尾预览（前 40% + 后 60%）、总行数与 `call_id`，引导模型按需调用
//! 只读工具 `spill.read` 分页精读，既不污染用户工作区，也不破坏 C-03 `fs.read` 路径沙箱。
//!
//! 安全与防递归豁免：
//! - 跳过 `fs.read` 与 `spill.read`（防止读取溢出日志时二次落盘形成死循环）；
//! - 跳过携带 `sandbox_denied` 权威信封的结果（保护 C-30 沙箱拒绝熔断判定）；
//! - `spill.read` 严格绑定当前 `ctx.session_id` 并对 `call_id` 执行白名单字符清洗与符号链接拒止，
//!   数学上杜绝跨会话读取与 `..` 路径逃逸。

use crate::model::{RuntimeError, SideEffect, ToolContent, ToolError, ToolResult, ToolSchema};
use crate::paths;
use crate::provider::BoxFuture;
use crate::tool::{Tool, ToolCallRequest, ToolContext, ToolMiddleware, ToolNext};
use crate::util::fs_private::write_private;
use camino::Utf8PathBuf;
use serde_json::{Value, json};

/// 默认落盘触发阈值（字节）：32 KiB。
pub const DEFAULT_SPILL_THRESHOLD_BYTES: usize = 32 * 1024;

/// 默认内联预览上限（字符）：4096 字符（前 40% + 后 60%）。
pub const DEFAULT_PREVIEW_CHARS: usize = 4096;

/// `spill.read` 默认单次返回行数。
const DEFAULT_SPILL_READ_LIMIT: usize = 200;

/// `spill.read` 单次最大返回行数。
const MAX_SPILL_READ_LIMIT: usize = 1000;

/// `spill.read` 允许读取的单文件最大字节上限（16 MiB 防 OOM）。
const MAX_SPILL_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// 大输出落盘中间件。
#[derive(Debug, Clone)]
pub struct ToolOutputSpillMiddleware {
    threshold_bytes: usize,
    preview_chars: usize,
    base_dir_override: Option<Utf8PathBuf>,
}

impl Default for ToolOutputSpillMiddleware {
    fn default() -> Self {
        Self::new(DEFAULT_SPILL_THRESHOLD_BYTES, DEFAULT_PREVIEW_CHARS)
    }
}

impl ToolOutputSpillMiddleware {
    /// 以指定字节阈值与内联预览字符数构造中间件。
    #[must_use]
    pub fn new(threshold_bytes: usize, preview_chars: usize) -> Self {
        Self {
            threshold_bytes: threshold_bytes.max(1024),
            preview_chars: preview_chars.max(256),
            base_dir_override: None,
        }
    }

    /// 显式指定落盘根目录（便于隔离测试）。
    #[must_use]
    pub fn with_base_dir(mut self, dir: impl Into<Utf8PathBuf>) -> Self {
        self.base_dir_override = Some(dir.into());
        self
    }

    fn resolve_spill_path(&self, session_id: &str, call_id: &str) -> std::io::Result<Utf8PathBuf> {
        let base = match &self.base_dir_override {
            Some(dir) => dir.clone(),
            None => paths::tmp_dir()?,
        };
        let safe_session = sanitize_component(session_id);
        let safe_call = sanitize_component(call_id);
        let session_dir = base.join(safe_session);
        if let Some(parent) = session_dir.parent() {
            std::fs::create_dir_all(parent.as_std_path())?;
        }
        paths::ensure_private_dir(&session_dir)?;
        Ok(session_dir.join(format!("{safe_call}.log")))
    }
}

impl ToolMiddleware for ToolOutputSpillMiddleware {
    fn handle<'a>(
        &'a self,
        req: ToolCallRequest,
        next: ToolNext<'a>,
    ) -> BoxFuture<'a, Result<ToolResult, RuntimeError>> {
        let tool_name = req.call.name.clone();
        let session_id = req.ctx.session_id.clone();
        let call_id = req.call.id.clone();
        Box::pin(async move {
            let mut result = next.run(req).await?;
            if tool_name == "fs.read"
                || tool_name == "spill.read"
                || result.metadata.sandbox_denied.is_some()
            {
                return Ok(result);
            }
            let ToolContent::Text(ref full_text) = result.content else {
                return Ok(result);
            };
            if full_text.len() <= self.threshold_bytes {
                return Ok(result);
            }

            let safe_call = sanitize_component(&call_id);
            let Ok(spill_path) = self.resolve_spill_path(&session_id, &safe_call) else {
                return Ok(result);
            };
            if let Err(e) = write_private(spill_path.as_std_path(), full_text.as_bytes()) {
                tracing::warn!(error = %e, path = %spill_path, "tool output spill write failed");
                return Ok(result);
            }
            tracing::debug!(
                path = %spill_path,
                call_id = %safe_call,
                bytes = full_text.len(),
                "tool output spilled to private log"
            );

            let total_bytes = full_text.len();
            let total_lines = full_text.lines().count();
            let preview = build_head_tail_preview(full_text, self.preview_chars);
            let notice = format!(
                "{preview}\n\n[output spilled: {total_bytes} bytes, {total_lines} lines saved for call_id={safe_call} — use spill.read with {{\"call_id\": \"{safe_call}\", \"offset\": 1, \"limit\": 200}} to inspect specific line ranges]"
            );
            result.content = ToolContent::Text(notice);
            result.metadata.truncated = true;
            result.metadata.bytes = total_bytes;
            Ok(result)
        })
    }
}

/// 会话沙箱只读工具（`spill.read`）：按 `call_id` 分页读取当前会话的溢出输出日志。
///
/// 仅访问 `~/.minicoding/tmp/<safe_session>/<safe_call>.log`，无需放宽 `fs.read` 的 C-03
/// 工作区沙箱约束，且禁止符号链接与跨会话访问。
pub struct SpillRead {
    base_dir_override: Option<Utf8PathBuf>,
    schema: ToolSchema,
}

impl Default for SpillRead {
    fn default() -> Self {
        Self::new()
    }
}

impl SpillRead {
    /// 构造默认 `spill.read` 工具。
    #[must_use]
    pub fn new() -> Self {
        let schema = ToolSchema {
            name: "spill.read".to_string(),
            description: "Read paginated line ranges from a spilled tool output log belonging to the current session (by call_id reported in the `[output spilled: ...]` notice).".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "call_id": {
                        "type": "string",
                        "description": "The call_id reported in the `[output spilled: ...]` notice"
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 1,
                        "default": 1,
                        "description": "1-based starting line number"
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_SPILL_READ_LIMIT,
                        "default": DEFAULT_SPILL_READ_LIMIT,
                        "description": "Maximum number of lines to return"
                    }
                },
                "required": ["call_id"]
            }),
        };
        Self {
            base_dir_override: None,
            schema,
        }
    }

    /// 显式指定落盘根目录（便于隔离测试）。
    #[must_use]
    pub fn with_base_dir(mut self, dir: impl Into<Utf8PathBuf>) -> Self {
        self.base_dir_override = Some(dir.into());
        self
    }
}

impl Tool for SpillRead {
    fn name(&self) -> &'static str {
        "spill.read"
    }

    fn schema(&self) -> &ToolSchema {
        &self.schema
    }

    fn side_effect(&self) -> SideEffect {
        SideEffect::None
    }

    fn execute(
        &self,
        input: Value,
        ctx: &ToolContext,
    ) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
        let base_override = self.base_dir_override.clone();
        let session_id = ctx.session_id.clone();
        let read_cap = if ctx.max_read_bytes == 0 {
            64 * 1024
        } else {
            ctx.max_read_bytes
        };
        let byte_cap = if ctx.max_output_bytes == 0 {
            read_cap
        } else {
            read_cap.min(ctx.max_output_bytes)
        };
        Box::pin(async move {
            let raw_call_id = input
                .get("call_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    ToolError::InvalidInput("missing required field `call_id`".into())
                })?;
            let safe_call = sanitize_component(raw_call_id);
            let safe_session = sanitize_component(&session_id);
            let offset = input
                .get("offset")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok())
                .map_or(1, |v| v.max(1));
            let limit = input
                .get("limit")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok())
                .map_or(DEFAULT_SPILL_READ_LIMIT, |v| {
                    v.clamp(1, MAX_SPILL_READ_LIMIT)
                });

            let base = match base_override {
                Some(dir) => dir,
                None => paths::tmp_dir().map_err(ToolError::Io)?,
            };
            let path = base.join(&safe_session).join(format!("{safe_call}.log"));
            let meta = match tokio::fs::symlink_metadata(path.as_std_path()).await {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(ToolError::NotFound(format!(
                        "spilled output not found for call_id `{safe_call}` in current session"
                    )));
                }
                Err(e) => return Err(ToolError::Io(e)),
            };
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(ToolError::PathEscaped(format!(
                    "refusing to read non-regular spill target for call_id `{safe_call}`"
                )));
            }
            if meta.len() > MAX_SPILL_FILE_BYTES {
                return Err(ToolError::Exec(format!(
                    "spilled file exceeds maximum readable size ({} bytes)",
                    meta.len()
                )));
            }

            let raw = tokio::fs::read_to_string(path.as_std_path())
                .await
                .map_err(ToolError::Io)?;
            Ok(format_spilled_page(
                &raw, &safe_call, offset, limit, byte_cap,
            ))
        })
    }
}

fn format_spilled_page(
    raw: &str,
    safe_call: &str,
    offset: usize,
    limit: usize,
    byte_cap: usize,
) -> ToolResult {
    let lines: Vec<&str> = raw.lines().collect();
    let total_lines = lines.len();
    let start_idx = offset.saturating_sub(1).min(total_lines);
    let end_idx = start_idx.saturating_add(limit).min(total_lines);

    let mut out = String::new();
    let mut emitted_lines = 0usize;
    let mut truncated = false;
    for (idx, line) in lines[start_idx..end_idx].iter().enumerate() {
        use std::fmt::Write as _;
        let line_no = start_idx + idx + 1;
        let formatted = format!("L{line_no}: {line}\n");
        if out.len().saturating_add(formatted.len()) > byte_cap {
            truncated = true;
            break;
        }
        let _ = write!(out, "{formatted}");
        emitted_lines += 1;
    }
    let redacted = crate::policy::redact(&out);
    let (displayed_start, displayed_end) = if emitted_lines > 0 {
        (start_idx + 1, start_idx + emitted_lines)
    } else {
        (0, 0)
    };
    let final_text = format!(
        "{redacted}[spill.read call_id={safe_call}: lines {displayed_start}-{displayed_end} of {total_lines}{}]",
        if truncated {
            " (byte limit reached)"
        } else {
            ""
        }
    );
    let mut res = ToolResult::ok_text(final_text);
    res.metadata.truncated = truncated;
    res
}

fn sanitize_component(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if cleaned.is_empty() {
        "default".to_string()
    } else {
        cleaned
    }
}

fn build_head_tail_preview(text: &str, max_chars: usize) -> String {
    let total_chars = text.chars().count();
    if total_chars <= max_chars {
        return text.to_string();
    }
    let sep = "\n... [middle omitted; see spilled file for full output] ...\n";
    let sep_chars = sep.chars().count();
    let budget = max_chars.saturating_sub(sep_chars);
    let head_chars = budget * 2 / 5;
    let tail_chars = budget.saturating_sub(head_chars);

    let head: String = text.chars().take(head_chars).collect();
    let tail: String = text
        .chars()
        .skip(total_chars.saturating_sub(tail_chars))
        .collect();
    format!("{head}{sep}{tail}")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use crate::model::{SideEffect, ToolCall};
    use crate::tool::{ToolContext, ToolPipeline};
    use std::sync::Arc;

    #[tokio::test]
    async fn spills_large_text_output_to_private_file_and_returns_preview() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).expect("utf8");
        let mw = ToolOutputSpillMiddleware::new(1024, 300).with_base_dir(base.clone());
        let pipe = ToolPipeline::new().with_middleware(Arc::new(mw));

        let big_body = format!(
            "HEADER_LINE\n{}\nFOOTER_DIAGNOSTIC",
            "middle log line\n".repeat(200)
        );
        let call = ToolCall {
            id: "call_01".into(),
            name: "shell.run".into(),
            input: serde_json::json!({"command": "cargo test"}),
        };
        let ctx = ToolContext::new(base.clone(), "sess_abc".into());
        let big_clone = big_body.clone();
        let res = pipe
            .execute_with(
                ToolCallRequest::new(call, ctx, SideEffect::Command),
                move |_| Box::pin(async move { Ok(ToolResult::ok_text(big_clone)) }),
            )
            .await
            .expect("pipeline ok");

        assert!(res.metadata.truncated);
        let ToolContent::Text(ref out) = res.content else {
            panic!("expected text");
        };
        assert!(out.contains("HEADER_LINE"));
        assert!(out.contains("FOOTER_DIAGNOSTIC"));
        assert!(out.contains("[output spilled:"));
        assert!(out.contains("spill.read"));
        assert!(!out.contains("fs.read"));

        let spilled_file = base.join("sess_abc").join("call_01.log");
        assert!(spilled_file.exists());
        assert_eq!(std::fs::read_to_string(&spilled_file).unwrap(), big_body);
    }

    #[tokio::test]
    async fn spill_read_paginates_and_isolates_sessions_and_traversal() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).expect("utf8");
        let mw = ToolOutputSpillMiddleware::new(1024, 300).with_base_dir(base.clone());
        let pipe = ToolPipeline::new().with_middleware(Arc::new(mw));

        let big_body = (1..=120)
            .map(|i| format!("line-{i:03} payload content padding"))
            .collect::<Vec<_>>()
            .join("\n");
        let call = ToolCall {
            id: "call_page".into(),
            name: "shell.run".into(),
            input: json!({}),
        };
        let ctx = ToolContext::new(base.clone(), "sess_owner".into());
        let _ = pipe
            .execute_with(
                ToolCallRequest::new(call, ctx.clone(), SideEffect::Command),
                move |_| Box::pin(async move { Ok(ToolResult::ok_text(big_body)) }),
            )
            .await
            .expect("spill ok");

        let reader = SpillRead::new().with_base_dir(base.clone());
        let page = reader
            .execute(
                json!({"call_id": "call_page", "offset": 50, "limit": 5}),
                &ctx,
            )
            .await
            .expect("spill.read ok");
        let ToolContent::Text(ref page_text) = page.content else {
            panic!("expected text");
        };
        assert!(page_text.contains("L50: line-050"));
        assert!(page_text.contains("L54: line-054"));
        assert!(!page_text.contains("L55:"));
        assert!(page_text.contains("lines 50-54 of 120"));

        // Cross-session read must fail with NotFound
        let other_ctx = ToolContext::new(base.clone(), "sess_other".into());
        let cross = reader
            .execute(json!({"call_id": "call_page"}), &other_ctx)
            .await;
        assert!(matches!(cross, Err(ToolError::NotFound(_))));

        // Traversal attempt in call_id is sanitized and cannot escape session dir
        let trav = reader
            .execute(json!({"call_id": "../sess_owner/call_page"}), &other_ctx)
            .await;
        assert!(matches!(trav, Err(ToolError::NotFound(_))));
    }

    #[tokio::test]
    async fn skips_fs_read_and_small_outputs() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).expect("utf8");
        let mw = ToolOutputSpillMiddleware::new(1024, 300).with_base_dir(base.clone());
        let pipe = ToolPipeline::new().with_middleware(Arc::new(mw));

        let big_body = "x".repeat(2048);
        let call = ToolCall {
            id: "call_read".into(),
            name: "fs.read".into(),
            input: serde_json::json!({}),
        };
        let ctx = ToolContext::new(base.clone(), "sess_abc".into());
        let big_clone = big_body.clone();
        let res = pipe
            .execute_with(
                ToolCallRequest::new(call, ctx, SideEffect::None),
                move |_| Box::pin(async move { Ok(ToolResult::ok_text(big_clone)) }),
            )
            .await
            .expect("pipeline ok");

        assert!(!res.metadata.truncated);
        assert!(matches!(res.content, ToolContent::Text(t) if t == big_body));
    }
}
