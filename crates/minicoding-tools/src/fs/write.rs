//! `fs.write`：整文件覆盖写入。

use crate::fs::journal_helper::record_change;
use crate::util::resolve_path;
use camino::Utf8PathBuf;
use minicoding_core::journal::FileChange;
use minicoding_core::model::{SideEffect, ToolError, ToolResult, ToolSchema};
use minicoding_core::provider::BoxFuture;
use minicoding_core::tool::{RenderIntent, Tool, ToolContext};
use serde::Deserialize;
use serde_json::json;

/// 整文件覆盖写入的工具。
pub struct FsWrite {
    schema: ToolSchema,
}

impl FsWrite {
    /// 创建 `fs.write` 工具实例。
    #[must_use]
    pub fn new() -> Self {
        let schema = ToolSchema {
            name: "fs.write".to_string(),
            description:
                "整文件覆盖写入（路径不可越界，相对路径基于工作目录解析；同名文件会被覆盖）。"
                    .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "文件路径（相对路径基于工作目录解析）。"
                    },
                    "content": {
                        "type": "string",
                        "description": "要写入的完整内容（覆盖原文件）。"
                    }
                },
                "required": ["path", "content"]
            }),
        };
        Self { schema }
    }
}

impl Default for FsWrite {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Deserialize)]
struct WriteInput {
    path: String,
    content: String,
}

impl Tool for FsWrite {
    fn name(&self) -> &'static str {
        "fs.write"
    }

    fn schema(&self) -> &ToolSchema {
        &self.schema
    }

    fn side_effect(&self) -> SideEffect {
        SideEffect::FileWrite
    }

    fn execute(
        &self,
        input: serde_json::Value,
        ctx: &ToolContext,
    ) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
        let workdir = ctx.workdir.clone();
        let journal = ctx.journal.clone();
        let max_read_bytes = ctx.max_read_bytes;
        Box::pin(async move {
            let args: WriteInput = serde_json::from_value(input)
                .map_err(|e| ToolError::InvalidInput(e.to_string()))?;
            let path = match resolve_path(&workdir, &args.path) {
                Ok(p) => p,
                // 父目录不存在时 `resolve_path` 返回 NotFound（util.rs：目标不存在需
                // 规范化父目录）；mkdir -p 语义：先创建父目录再重试解析（模型常写
                // 新目录下的文件，不建目录会失败并触发无谓重试/权限询问）
                Err(ToolError::NotFound(_)) => {
                    let candidate = if std::path::Path::new(&args.path).is_absolute() {
                        Utf8PathBuf::from(&args.path)
                    } else {
                        workdir.join(&args.path)
                    };
                    // 建目录前对候选路径父链做 workdir 包容校验——NotFound
                    // 分支绕过了 resolve_path 的越界检查，不能让 mkdir 逸出
                    crate::util::assert_within_workdir(&workdir, &candidate)?;
                    if let Some(parent) = candidate.parent() {
                        tokio::fs::create_dir_all(parent)
                            .await
                            .map_err(ToolError::Io)?;
                    }
                    resolve_path(&workdir, &args.path)?
                }
                Err(e) => return Err(e),
            };

            // 仅在启用 journal 且原文件不超过 max_read_bytes 时读取 before 快照（防覆盖大文件 OOM，C-07）。
            let (should_record, before) = if journal.is_some() {
                match tokio::fs::metadata(&path).await {
                    Ok(meta) if meta.len() > max_read_bytes as u64 => (false, None),
                    Ok(_) => (true, tokio::fs::read(&path).await.ok()),
                    Err(_) => (true, None),
                }
            } else {
                (false, None)
            };

            let written_len = args.content.len();
            // 原子写（tmp + rename）——直接覆盖在崩溃时可能截断文件。
            crate::util::atomic_write(&path, args.content.as_bytes())
                .await
                .map_err(ToolError::Io)?;

            // 记入 journal（若注入且未超单文件上限；C-28）
            if should_record {
                let after = args.content.into_bytes();
                let change = match before {
                    None => FileChange::Created {
                        path: path.clone(),
                        content: after,
                    },
                    Some(b) => FileChange::Written {
                        path: path.clone(),
                        before: Some(b),
                        after,
                    },
                };
                record_change(journal.as_ref(), change).await;
            }

            Ok(ToolResult::ok_text(format!(
                "wrote {written_len} bytes to {}",
                args.path
            )))
        })
    }

    /// 渲染意图：写入确认消息，文本直出。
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
    async fn write_new_file_succeeds() {
        let (tmp, workdir) = make_workdir();
        let file_path = tmp.path().join("new.txt");
        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsWrite::new();
        let result = tool
            .execute(json!({"path": "new.txt", "content": "hello world"}), &ctx)
            .await
            .expect("write ok");
        assert!(!result.is_error);
        assert!(text_of(&result).contains("wrote 11 bytes"));
        // 文件已创建且内容正确
        assert_eq!(std::fs::read_to_string(&file_path).unwrap(), "hello world");
    }

    #[tokio::test]
    async fn write_overwrite_existing_file_succeeds() {
        let (tmp, workdir) = make_workdir();
        let file_path = tmp.path().join("a.txt");
        std::fs::write(&file_path, "old content").expect("write");
        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsWrite::new();
        let result = tool
            .execute(json!({"path": "a.txt", "content": "new content"}), &ctx)
            .await
            .expect("write ok");
        assert!(!result.is_error);
        // 文件被覆盖
        assert_eq!(std::fs::read_to_string(&file_path).unwrap(), "new content");
    }

    #[tokio::test]
    async fn write_to_nonexistent_subdir_creates_parent_dirs() {
        let (_tmp, workdir) = make_workdir();
        let ctx = ToolContext::new(workdir.clone(), "test".to_string());
        let tool = FsWrite::new();
        // mkdir -p 语义：父目录不存在时先创建（resolve_path 对 "nodir/file.txt"
        // 会先返回 NotFound，write.rs 建目录后重试解析）
        let result = tool
            .execute(json!({"path": "nodir/deep/file.txt", "content": "x"}), &ctx)
            .await
            .expect("should create parent dirs");
        assert!(text_of(&result).contains("wrote"));
        assert_eq!(
            std::fs::read_to_string(workdir.join("nodir/deep/file.txt")).unwrap(),
            "x"
        );
    }

    #[tokio::test]
    async fn write_path_escaped_rejected() {
        let (_tmp, workdir) = make_workdir();
        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsWrite::new();
        let err = tool
            .execute(json!({"path": "../escape.txt", "content": "x"}), &ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::PathEscaped(_)));
    }

    #[tokio::test]
    async fn write_empty_content_succeeds() {
        let (tmp, workdir) = make_workdir();
        let file_path = tmp.path().join("empty.txt");
        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsWrite::new();
        let result = tool
            .execute(json!({"path": "empty.txt", "content": ""}), &ctx)
            .await
            .expect("write ok");
        assert!(!result.is_error);
        assert!(text_of(&result).contains("wrote 0 bytes"));
        assert_eq!(std::fs::read_to_string(&file_path).unwrap(), "");
    }

    #[tokio::test]
    async fn write_to_existing_subdir_succeeds() {
        let (tmp, workdir) = make_workdir();
        std::fs::create_dir(tmp.path().join("sub")).expect("mkdir");
        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsWrite::new();
        let result = tool
            .execute(json!({"path": "sub/a.txt", "content": "data"}), &ctx)
            .await
            .expect("write ok");
        assert!(!result.is_error);
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("sub").join("a.txt")).unwrap(),
            "data"
        );
    }

    #[test]
    fn write_side_effect_is_file_write() {
        let tool = FsWrite::new();
        assert_eq!(tool.side_effect(), SideEffect::FileWrite);
        assert!(!tool.is_read_only());
    }

    #[test]
    fn write_schema_name_correct() {
        let tool = FsWrite::new();
        assert_eq!(tool.name(), "fs.write");
        assert_eq!(tool.schema().name, "fs.write");
    }

    #[tokio::test]
    async fn write_missing_fields_returns_invalid_input() {
        let (_tmp, workdir) = make_workdir();
        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsWrite::new();
        let err = tool
            .execute(json!({"path": "a.txt"}), &ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput(_)));
    }

    #[tokio::test]
    async fn write_multibyte_content_byte_count_correct() {
        let (tmp, workdir) = make_workdir();
        let file_path = tmp.path().join("zh.txt");
        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsWrite::new();
        // 中文每个字符 3 字节，"你好" = 6 字节
        let result = tool
            .execute(json!({"path": "zh.txt", "content": "你好"}), &ctx)
            .await
            .expect("write ok");
        assert!(text_of(&result).contains("wrote 6 bytes"));
        assert_eq!(std::fs::read_to_string(&file_path).unwrap(), "你好");
    }
}
