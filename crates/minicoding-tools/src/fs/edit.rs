//! `fs.edit`：精确字符串替换 + 唯一性校验。

use crate::util::resolve_path;
use minicoding_core::model::{SideEffect, ToolError, ToolResult, ToolSchema};
use minicoding_core::provider::BoxFuture;
use minicoding_core::tool::{RenderIntent, Tool, ToolContext};
use serde::Deserialize;
use serde_json::json;

/// 精确字符串替换的工具（带唯一性校验）。
pub struct FsEdit {
    schema: ToolSchema,
}

impl FsEdit {
    /// 创建 `fs.edit` 工具实例。
    #[must_use]
    pub fn new() -> Self {
        let schema = ToolSchema {
            name: "fs.edit".to_string(),
            description: "精确编辑文件：支持两种模式——(1) Hashline 行寻址模式：传入 checksum + start_line + end_line + new_string（可选 start_hash/end_hash 校验，无需复述旧文本）；(2) 传统模式：传入 old_string + new_string（默认要求唯一匹配；replace_all=true 替换全部）。"
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "文件路径（相对路径基于工作目录解析）。"
                    },
                    "old_string": {
                        "type": "string",
                        "description": "传统模式：待替换的精确字符串（必须在文件中唯一匹配）。"
                    },
                    "new_string": {
                        "type": "string",
                        "description": "替换后的新字符串。"
                    },
                    "replace_all": {
                        "type": "boolean",
                        "description": "传统模式：为 true 时替换全部匹配（默认 false）。"
                    },
                    "checksum": {
                        "type": "string",
                        "description": "Hashline 模式：fs.read(with_hashes=true) 返回的 12 位文件 checksum。"
                    },
                    "start_line": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Hashline 模式：1-based 起始行号（含）。"
                    },
                    "end_line": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Hashline 模式：1-based 结束行号（含）。"
                    },
                    "start_hash": {
                        "type": "string",
                        "description": "Hashline 模式（可选）：起始行 4 位锚点哈希校验。"
                    },
                    "end_hash": {
                        "type": "string",
                        "description": "Hashline 模式（可选）：结束行 4 位锚点哈希校验。"
                    }
                },
                "required": ["path", "new_string"]
            }),
        };
        Self { schema }
    }
}

impl Default for FsEdit {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Deserialize)]
struct EditInput {
    path: String,
    old_string: Option<String>,
    new_string: String,
    #[serde(default)]
    replace_all: bool,
    checksum: Option<String>,
    start_line: Option<usize>,
    end_line: Option<usize>,
    start_hash: Option<String>,
    end_hash: Option<String>,
}

impl Tool for FsEdit {
    fn name(&self) -> &'static str {
        "fs.edit"
    }

    fn schema(&self) -> &ToolSchema {
        &self.schema
    }

    fn side_effect(&self) -> SideEffect {
        SideEffect::FileWrite
    }

    #[allow(clippy::too_many_lines)]
    fn execute(
        &self,
        input: serde_json::Value,
        ctx: &ToolContext,
    ) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
        let workdir = ctx.workdir.clone();
        let max_read_bytes = ctx.max_read_bytes;
        Box::pin(async move {
            let args: EditInput = serde_json::from_value(input)
                .map_err(|e| ToolError::InvalidInput(e.to_string()))?;

            let use_hashline =
                args.checksum.is_some() || args.start_line.is_some() || args.end_line.is_some();

            if !use_hashline {
                let Some(ref old_str) = args.old_string else {
                    return Err(ToolError::InvalidInput(
                        "missing `old_string` (or provide `checksum` + `start_line` + `end_line` for Hashline mode)".into(),
                    ));
                };
                if old_str == &args.new_string {
                    return Ok(ToolResult::err_text(
                        "old_string equals new_string: nothing to do",
                    ));
                }
            }

            let path = resolve_path(&workdir, &args.path)?;

            let content = crate::fs::read_editable_file(&path, &args.path, max_read_bytes).await?;

            let (new_content, summary) = if use_hashline {
                if let Some(msg) =
                    crate::fs::sensitive_redacted_hashline_guard(&args.path, &path, &content)
                {
                    return Ok(ToolResult::err_text(msg));
                }
                let checksum = args.checksum.as_deref().ok_or_else(|| {
                    ToolError::InvalidInput("Hashline mode requires `checksum`".into())
                })?;
                let start_line = args.start_line.ok_or_else(|| {
                    ToolError::InvalidInput("Hashline mode requires `start_line`".into())
                })?;
                let end_line = args.end_line.ok_or_else(|| {
                    ToolError::InvalidInput("Hashline mode requires `end_line`".into())
                })?;
                let edit = crate::fs::hashline::HashlineEdit {
                    start_line,
                    end_line,
                    new_string: args.new_string,
                    start_hash: args.start_hash,
                    end_hash: args.end_hash,
                };
                match crate::fs::hashline::apply_hashline_edits(&content, checksum, &[edit]) {
                    Ok(updated) => {
                        let new_cs = crate::fs::hashline::file_checksum(&updated);
                        (
                            updated,
                            format!(
                                "edited {} (lines {start_line}-{end_line}, new checksum: {new_cs})",
                                args.path
                            ),
                        )
                    }
                    Err(e) => {
                        let actionable = crate::fs::format_hashline_error_redacted(
                            &args.path,
                            &path,
                            &content,
                            &e,
                            Some(start_line),
                        );
                        return Ok(ToolResult::err_text(actionable));
                    }
                }
            } else {
                let old_string = args.old_string.as_deref().unwrap_or_default();
                let updated = match crate::fs::replace_text_preserving_eol(
                    &content,
                    old_string,
                    &args.new_string,
                    args.replace_all,
                ) {
                    Ok(u) => u,
                    Err(crate::fs::TextReplaceError::NotFound) => {
                        let hint = if crate::fs::sensitive_redacted_hashline_guard(
                            &args.path, &path, &content,
                        )
                        .is_some()
                        {
                            "call `fs.read` to inspect non-secret lines and retry with exact `old_string` (Hashline is disabled on redacted sensitive files)."
                        } else {
                            "call `fs.read` with `with_hashes=true` to inspect exact lines and retry using Hashline (`checksum` + `start_line`/`end_line`)."
                        };
                        return Ok(ToolResult::err_text(format!(
                            "old_string not found in {}: {hint}",
                            args.path
                        )));
                    }
                    Err(crate::fs::TextReplaceError::NotUnique(count)) => {
                        return Ok(ToolResult::err_text(format!(
                            "old_string is not unique ({count} matches) in {}: provide more context or set replace_all=true",
                            args.path
                        )));
                    }
                };
                (updated, format!("edited {}", args.path))
            };
            // 原子写（tmp + rename）
            crate::util::atomic_write(&path, new_content.as_bytes())
                .await
                .map_err(ToolError::Io)?;

            Ok(ToolResult::ok_text(summary))
        })
    }

    /// 渲染意图：编辑确认消息，文本直出。
    fn render_output(&self, result: &ToolResult) -> RenderIntent {
        RenderIntent::default_for(result)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use camino::Utf8PathBuf;
    use minicoding_core::model::{SideEffect, ToolContent, ToolError};
    use minicoding_core::tool::Tool;
    use tempfile::TempDir;

    /// 创建临时 workdir 并返回 `(TempDir, 规范化后的 workdir 路径)`。
    fn make_workdir() -> (TempDir, Utf8PathBuf) {
        let tmp = TempDir::new().expect("create tempdir");
        let canon = Utf8PathBuf::from_path_buf(tmp.path().canonicalize().expect("canonicalize"))
            .expect("utf-8 path");
        (tmp, canon)
    }

    /// 从 `ToolResult` 提取文本内容。
    fn text_of(result: &ToolResult) -> &str {
        match &result.content {
            ToolContent::Text(t) => t,
            _ => panic!("expected text content"),
        }
    }

    #[tokio::test]
    async fn edit_simple_replace_succeeds() {
        let (tmp, workdir) = make_workdir();
        let file_path = tmp.path().join("a.txt");
        std::fs::write(&file_path, "hello world").expect("write");
        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsEdit::new();
        let result = tool
            .execute(
                json!({"path": "a.txt", "old_string": "hello", "new_string": "goodbye"}),
                &ctx,
            )
            .await
            .expect("edit ok");
        assert!(!result.is_error);
        assert!(text_of(&result).contains("edited a.txt"));
        // 文件内容已替换
        assert_eq!(
            std::fs::read_to_string(&file_path).unwrap(),
            "goodbye world"
        );
    }

    #[tokio::test]
    async fn edit_old_string_not_found_returns_error_result() {
        let (tmp, workdir) = make_workdir();
        std::fs::write(tmp.path().join("a.txt"), "hello world").expect("write");
        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsEdit::new();
        let result = tool
            .execute(
                json!({"path": "a.txt", "old_string": "nonexistent", "new_string": "x"}),
                &ctx,
            )
            .await
            .expect("soft error returned as ok result");
        // 软错误：is_error=true，文件未被修改
        assert!(result.is_error);
        assert!(text_of(&result).contains("not found"));
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("a.txt")).unwrap(),
            "hello world"
        );
    }

    #[tokio::test]
    async fn edit_multiple_matches_returns_not_unique_error() {
        let (tmp, workdir) = make_workdir();
        // "foo" 出现两次 → 非唯一
        std::fs::write(tmp.path().join("a.txt"), "foo bar foo").expect("write");
        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsEdit::new();
        let result = tool
            .execute(
                json!({"path": "a.txt", "old_string": "foo", "new_string": "x"}),
                &ctx,
            )
            .await
            .expect("soft error");
        assert!(result.is_error);
        assert!(text_of(&result).contains("not unique"));
        // 文件未被修改
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("a.txt")).unwrap(),
            "foo bar foo"
        );
    }

    #[tokio::test]
    async fn edit_nonexistent_file_returns_not_found() {
        let (_tmp, workdir) = make_workdir();
        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsEdit::new();
        let err = tool
            .execute(
                json!({"path": "no_such.txt", "old_string": "a", "new_string": "b"}),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::NotFound(_)));
    }

    #[tokio::test]
    async fn edit_same_old_new_returns_nothing_to_do() {
        let (tmp, workdir) = make_workdir();
        std::fs::write(tmp.path().join("a.txt"), "hello").expect("write");
        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsEdit::new();
        let result = tool
            .execute(
                json!({"path": "a.txt", "old_string": "hello", "new_string": "hello"}),
                &ctx,
            )
            .await
            .expect("ok");
        // 新旧相同 → 软错误（nothing to do），不执行 IO
        assert!(result.is_error);
        assert!(text_of(&result).contains("nothing to do"));
    }

    #[tokio::test]
    async fn edit_path_escaped_rejected() {
        let (_tmp, workdir) = make_workdir();
        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsEdit::new();
        let err = tool
            .execute(
                json!({"path": "../escape.txt", "old_string": "a", "new_string": "b"}),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::PathEscaped(_)));
    }

    #[tokio::test]
    async fn edit_unique_match_with_context_replaces_correctly() {
        let (tmp, workdir) = make_workdir();
        // 两次 "foo"，但 "foo bar" 唯一
        std::fs::write(tmp.path().join("a.txt"), "foo bar\nfoo baz").expect("write");
        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsEdit::new();
        let result = tool
            .execute(
                json!({"path": "a.txt", "old_string": "foo bar", "new_string": "X bar"}),
                &ctx,
            )
            .await
            .expect("edit ok");
        assert!(!result.is_error);
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("a.txt")).unwrap(),
            "X bar\nfoo baz"
        );
    }

    #[test]
    fn edit_side_effect_is_file_write() {
        let tool = FsEdit::new();
        assert_eq!(tool.side_effect(), SideEffect::FileWrite);
        assert!(!tool.is_read_only());
    }

    #[test]
    fn edit_schema_name_correct() {
        let tool = FsEdit::new();
        assert_eq!(tool.name(), "fs.edit");
        assert_eq!(tool.schema().name, "fs.edit");
    }

    #[tokio::test]
    async fn edit_missing_fields_returns_invalid_input() {
        let (_tmp, workdir) = make_workdir();
        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsEdit::new();
        let err = tool
            .execute(json!({"path": "a.txt"}), &ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput(_)));
    }

    #[tokio::test]
    async fn hashline_edit_on_redacted_sensitive_file_fails_fast_without_checksum_deadlock() {
        let (tmp, workdir) = make_workdir();
        let env_path = tmp.path().join(".env");
        let raw = "APP_ENV=dev\nAPI_KEY=sk-secret-1234567890abcdef\n";
        std::fs::write(&env_path, raw).expect("write .env");
        let redacted_cs = crate::fs::hashline::file_checksum(&minicoding_core::policy::redact(raw));
        let raw_cs = crate::fs::hashline::file_checksum(raw);

        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsEdit::new();
        let res = tool
            .execute(
                json!({
                    "path": ".env",
                    "checksum": redacted_cs,
                    "start_line": 1,
                    "end_line": 1,
                    "new_string": "APP_ENV=prod"
                }),
                &ctx,
            )
            .await
            .expect("returns actionable error result");
        assert!(res.is_error);
        let text = text_of(&res);
        assert!(text.contains("Hashline mode is disabled"));
        assert!(text.contains("old_string"));
        assert!(
            !text.contains(&raw_cs),
            "must not leak raw disk checksum of redacted file: {text}"
        );
    }
}
