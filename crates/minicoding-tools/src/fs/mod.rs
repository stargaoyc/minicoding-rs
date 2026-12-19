//! 文件系统工具（只读：`fs.read`/`fs.list`/`fs.glob`/`fs.grep`；写入：`fs.write`/
//! `fs.edit`/`fs.multiedit`/`fs.delete`）。

mod delete;
mod edit;
mod glob;
mod grep;
pub mod hashline;
mod journal_helper;
mod list;
mod multiedit;
mod read;
mod write;

pub use delete::FsDelete;
pub use edit::FsEdit;
pub use glob::FsGlob;
pub use grep::FsGrep;
pub use list::FsList;
pub use multiedit::FsMultiEdit;
pub use read::FsRead;
pub use write::FsWrite;

use minicoding_core::tool::ToolRegistry;
use std::sync::Arc;

/// 判定路径是否指向敏感文件（`.env*`/`credentials`/`*.pem`/`*.key` 等）。
///
/// 统一委托 `minicoding_core::policy::is_sensitive_path` 单一事实源（大小写不敏感）。
#[must_use]
pub fn is_sensitive_path(path: &camino::Utf8Path) -> bool {
    minicoding_core::policy::is_sensitive_path(path)
}

/// 统一读取待编辑文件（带内存体积上限校验与友好 `NotFound` 错误映射，供 `fs.edit` / `fs.multiedit` 复用）。
pub(crate) async fn read_editable_file(
    path: &camino::Utf8Path,
    display_path: &str,
    max_read_bytes: usize,
) -> Result<String, minicoding_core::model::ToolError> {
    if let Ok(meta) = tokio::fs::metadata(path).await
        && meta.len() > max_read_bytes as u64
    {
        return Err(minicoding_core::model::ToolError::Io(
            std::io::Error::other(format!(
                "file too large to edit in memory: {} bytes > limit {} bytes",
                meta.len(),
                max_read_bytes
            )),
        ));
    }
    tokio::fs::read_to_string(path)
        .await
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                minicoding_core::model::ToolError::NotFound(display_path.to_string())
            }
            _ => minicoding_core::model::ToolError::Io(e),
        })
}

/// 统一格式化 Hashline 错误切片：敏感文件必须先经 `policy::redact` 脱敏再返回上下文行（C-04）。
pub(crate) fn format_hashline_error_redacted(
    path: &camino::Utf8Path,
    content: &str,
    err: &hashline::HashlineError,
    hint_line: Option<usize>,
) -> String {
    if is_sensitive_path(path) {
        let redacted = minicoding_core::policy::redact(content);
        hashline::format_actionable_hashline_error(&redacted, err, hint_line)
    } else {
        hashline::format_actionable_hashline_error(content, err, hint_line)
    }
}

/// 注册全部只读 fs 工具到 `registry`。
pub fn register_readonly_tools(registry: &mut ToolRegistry) {
    registry.register(Arc::new(FsRead::new()));
    registry.register(Arc::new(FsList::new()));
    registry.register(Arc::new(FsGlob::new()));
    registry.register(Arc::new(FsGrep::new()));
}

/// 注册全部写入 fs 工具到 `registry`（`SideEffect::FileWrite`，需经权限审批）。
pub fn register_write_tools(registry: &mut ToolRegistry) {
    registry.register(Arc::new(FsWrite::new()));
    registry.register(Arc::new(FsEdit::new()));
    registry.register(Arc::new(FsMultiEdit::new()));
    registry.register(Arc::new(FsDelete::new()));
}
