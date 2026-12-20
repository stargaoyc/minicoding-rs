//! 跨会话工作进度更新工具（`progress.update`，RFC-0009）。
//!
//! 仅允许读写固定路径 `<workdir>/.minicoding/progress.md`，不接受任意目标路径参数，
//! 既让长任务模型随时更新结构化进度（目标 / 已完成 / 下一步 / 阻塞项）供压缩与跨重启恢复，
//! 又绝不放宽 `fs.write`/`fs.edit` 对 `.minicoding/` 其余敏感配置的写保护。

use crate::model::{SideEffect, ToolError, ToolResult, ToolSchema};
use crate::prompt::contributors::progress::{MAX_PROGRESS_BYTES, PROGRESS_REL_PATH};
use crate::provider::BoxFuture;
use crate::tool::{RenderIntent, Tool, ToolContext};
use crate::util::fs_private::write_private;
use serde::Deserialize;
use serde_json::json;

/// 受限跨会话进度更新工具（`progress.update`）。
pub struct ProgressUpdate {
    schema: ToolSchema,
}

impl Default for ProgressUpdate {
    fn default() -> Self {
        Self::new()
    }
}

impl ProgressUpdate {
    /// 构造 `progress.update` 工具实例。
    #[must_use]
    pub fn new() -> Self {
        let schema = ToolSchema {
            name: "progress.update".to_string(),
            description: "Update the persistent cross-session progress artifact at `.minicoding/progress.md` (goals, completed milestones, next steps, blockers). Automatically injected after compaction and across restarts. Restricted strictly to `.minicoding/progress.md` (max 8 KiB).".to_string(),
            input_schema: json!({
                "type": "object",
                "required": ["content"],
                "properties": {
                    "content": {
                        "type": "string",
                        "description": "Concise Markdown progress summary (goals, done, next steps, blockers; max 8 KiB)."
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["replace", "append"],
                        "default": "replace",
                        "description": "Overwrite (`replace`, default) or append a new timestamped note (`append`)."
                    }
                }
            }),
        };
        Self { schema }
    }
}

#[derive(Debug, Deserialize)]
struct ProgressUpdateInput {
    content: String,
    #[serde(default = "default_mode")]
    mode: String,
}

fn default_mode() -> String {
    "replace".to_string()
}

impl Tool for ProgressUpdate {
    fn name(&self) -> &'static str {
        "progress.update"
    }

    fn schema(&self) -> &ToolSchema {
        &self.schema
    }

    fn side_effect(&self) -> SideEffect {
        SideEffect::FileWrite
    }

    fn execute(
        &self,
        params: serde_json::Value,
        ctx: &ToolContext,
    ) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
        let workdir = ctx.workdir.clone();
        Box::pin(async move {
            let input: ProgressUpdateInput = serde_json::from_value(params).map_err(|e| {
                ToolError::InvalidInput(format!("invalid progress.update input: {e}"))
            })?;
            let mode = input.mode.trim().to_ascii_lowercase();
            if mode != "replace" && mode != "append" {
                return Err(ToolError::InvalidInput(format!(
                    "unsupported mode `{mode}`: expected `replace` or `append`"
                )));
            }
            let sanitized = crate::policy::redact(input.content.trim());
            if sanitized.is_empty() {
                return Err(ToolError::InvalidInput(
                    "progress content cannot be empty".to_string(),
                ));
            }

            let target = workdir.join(PROGRESS_REL_PATH);
            let written_bytes = tokio::task::spawn_blocking(move || -> Result<usize, ToolError> {
                let std_target = target.as_std_path();
                let parent = std_target.parent().ok_or_else(|| {
                    ToolError::Exec("failed to resolve .minicoding parent dir".to_string())
                })?;
                if let Ok(pmeta) = std::fs::symlink_metadata(parent)
                    && pmeta.file_type().is_symlink()
                {
                    return Err(ToolError::PathEscaped(
                        "refusing to write through symlinked .minicoding directory".to_string(),
                    ));
                }
                std::fs::create_dir_all(parent).map_err(ToolError::Io)?;
                if let Ok(tmeta) = std::fs::symlink_metadata(std_target)
                    && tmeta.file_type().is_symlink()
                {
                    return Err(ToolError::PathEscaped(
                        "refusing to write through symlinked progress.md".to_string(),
                    ));
                }

                let final_content = if mode == "append" && std_target.is_file() {
                    let existing = std::fs::read_to_string(std_target).unwrap_or_default();
                    let trimmed = existing.trim_end();
                    if trimmed.is_empty() {
                        format!("{sanitized}\n")
                    } else {
                        format!("{trimmed}\n\n{sanitized}\n")
                    }
                } else {
                    format!("{sanitized}\n")
                };

                if final_content.len() > MAX_PROGRESS_BYTES {
                    return Err(ToolError::InvalidInput(format!(
                        "progress.md exceeds {MAX_PROGRESS_BYTES} bytes limit ({} bytes); keep progress concise",
                        final_content.len()
                    )));
                }
                write_private(std_target, final_content.as_bytes()).map_err(ToolError::Io)?;
                Ok(final_content.len())
            })
            .await
            .map_err(|e| ToolError::Exec(format!("progress.update task failed: {e}")))??;

            Ok(ToolResult::ok_text(format!(
                "Updated `{PROGRESS_REL_PATH}` ({written_bytes} bytes)."
            )))
        })
    }

    fn render_output(&self, result: &ToolResult) -> RenderIntent {
        RenderIntent::default_for(result)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use camino::Utf8PathBuf;

    #[tokio::test]
    async fn progress_update_replace_and_append_work_within_limit() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let workdir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).expect("utf8");
        let ctx = ToolContext::new(workdir.clone(), "s1".to_string());
        let tool = ProgressUpdate::new();

        tool.execute(json!({ "content": "## Goal\nShip RFC-0009" }), &ctx)
            .await
            .expect("replace ok");
        tool.execute(
            json!({ "content": "- [x] Wave 1 done", "mode": "append" }),
            &ctx,
        )
        .await
        .expect("append ok");

        let disk = std::fs::read_to_string(workdir.join(PROGRESS_REL_PATH)).expect("read");
        assert!(disk.contains("Ship RFC-0009"));
        assert!(disk.contains("Wave 1 done"));

        let huge = "x".repeat(MAX_PROGRESS_BYTES + 10);
        let err = tool
            .execute(json!({ "content": huge }), &ctx)
            .await
            .expect_err("oversized should fail");
        assert!(matches!(err, ToolError::InvalidInput(_)));
    }
}
