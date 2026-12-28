//! 文件系统工具（只读：`fs.read`/`fs.list`/`fs.glob`/`fs.grep`；写入：`fs.write`/
//! `fs.edit`/`fs.multiedit`/`fs.delete`）。

mod delete;
mod edit;
mod glob;
mod grep;
pub mod hashline;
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

/// 统一有界读取待编辑文件（`File::take(max_read_bytes + 1)` 关闭 `metadata()` 到读盘之间的 TOCTOU OOM 窗口，
/// 供 `fs.edit` / `fs.multiedit` 复用，C-07）。
pub(crate) async fn read_editable_file(
    path: &camino::Utf8Path,
    display_path: &str,
    max_read_bytes: usize,
) -> Result<String, minicoding_core::model::ToolError> {
    use tokio::io::AsyncReadExt;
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
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                minicoding_core::model::ToolError::NotFound(display_path.to_string())
            }
            _ => minicoding_core::model::ToolError::Io(e),
        })?;
    let limit = u64::try_from(max_read_bytes.saturating_add(1)).unwrap_or(u64::MAX);
    let mut buf = Vec::with_capacity(max_read_bytes.min(64 * 1024));
    file.take(limit)
        .read_to_end(&mut buf)
        .await
        .map_err(minicoding_core::model::ToolError::Io)?;
    if buf.len() > max_read_bytes {
        return Err(minicoding_core::model::ToolError::Io(
            std::io::Error::other(format!(
                "file too large to edit in memory: > limit {max_read_bytes} bytes"
            )),
        ));
    }
    String::from_utf8(buf).map_err(|e| {
        minicoding_core::model::ToolError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("file `{display_path}` is not valid UTF-8: {e}"),
        ))
    })
}

/// 判定用户传入路径或规范化目标路径是否指向敏感文件（同时覆盖指向普通文件的 `.env` 符号链接，C-04）。
#[must_use]
pub(crate) fn is_sensitive_edit_path(
    display_path: &str,
    canonical_path: &camino::Utf8Path,
) -> bool {
    is_sensitive_path(camino::Utf8Path::new(display_path)) || is_sensitive_path(canonical_path)
}

/// 若文件属敏感路径且实际包含会被 `policy::redact` 改写的密钥明文，返回提示消息并禁用 Hashline 模式，
/// 彻底消除 `fs.read(with_hashes=true)`（脱敏校验和）与 `fs.edit`/`fs.multiedit`（磁盘原文校验和）之间的 Checksum 死锁（C-04）。
pub(crate) fn sensitive_redacted_hashline_guard(
    display_path: &str,
    canonical_path: &camino::Utf8Path,
    raw_content: &str,
) -> Option<String> {
    if !is_sensitive_edit_path(display_path, canonical_path) {
        return None;
    }
    if minicoding_core::policy::redact(raw_content) == raw_content {
        return None;
    }
    Some(format!(
        "Hashline mode is disabled for `{display_path}` because the file contains redacted secrets (C-04), \
         so redacted read checksums intentionally differ from raw disk content. \
         Retry using traditional `old_string`/`new_string` mode on non-secret lines, or ask the user to edit secrets directly."
    ))
}

/// 统一格式化 Hashline 错误切片：敏感文件必须先经 `policy::redact` 脱敏再返回上下文行（C-04）。
pub(crate) fn format_hashline_error_redacted(
    display_path: &str,
    path: &camino::Utf8Path,
    content: &str,
    err: &hashline::HashlineError,
    hint_line: Option<usize>,
) -> String {
    if is_sensitive_edit_path(display_path, path) {
        let redacted = minicoding_core::policy::redact(content);
        hashline::format_actionable_hashline_error(&redacted, err, hint_line)
    } else {
        hashline::format_actionable_hashline_error(content, err, hint_line)
    }
}

/// 文本替换匹配失败原因（`fs.edit` / `fs.multiedit` 共用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TextReplaceError {
    NotFound,
    NotUnique(usize),
}

/// 在保留目标文件原始行尾风格（LF / CRLF）的前提下执行唯一或全量文本替换。
///
/// 优先精确匹配；若未命中且目标文件为 CRLF 而模型入参仅含 LF（Windows 常见场景），
/// 自动将 `old_string` / `new_string` 对齐为 CRLF 再匹配替换，避免多行编辑误报 `old_string not found`。
pub(crate) fn replace_text_preserving_eol(
    content: &str,
    old_string: &str,
    new_string: &str,
    replace_all: bool,
) -> Result<String, TextReplaceError> {
    let exact_count = content.matches(old_string).count();
    if exact_count > 0 {
        if exact_count > 1 && !replace_all {
            return Err(TextReplaceError::NotUnique(exact_count));
        }
        return Ok(if replace_all {
            content.replace(old_string, new_string)
        } else {
            content.replacen(old_string, new_string, 1)
        });
    }

    if content.contains("\r\n") && !old_string.contains("\r\n") && old_string.contains('\n') {
        let old_crlf = old_string.replace('\n', "\r\n");
        let crlf_count = content.matches(&old_crlf).count();
        if crlf_count == 0 {
            return Err(TextReplaceError::NotFound);
        }
        if crlf_count > 1 && !replace_all {
            return Err(TextReplaceError::NotUnique(crlf_count));
        }
        let new_crlf = new_string.replace("\r\n", "\n").replace('\n', "\r\n");
        return Ok(if replace_all {
            content.replace(&old_crlf, &new_crlf)
        } else {
            content.replacen(&old_crlf, &new_crlf, 1)
        });
    }

    Err(TextReplaceError::NotFound)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replace_text_handles_crlf_file_with_lf_pattern_and_preserves_crlf() {
        let crlf_doc = "pub struct Cfg {\r\n    pub retries: u32,\r\n}\r\n";
        let updated = replace_text_preserving_eol(
            crlf_doc,
            "    pub retries: u32,\n}",
            "    pub retries: u32,\n    pub timeout_ms: u64,\n}",
            false,
        )
        .expect("LF pattern should match CRLF file");
        assert_eq!(
            updated,
            "pub struct Cfg {\r\n    pub retries: u32,\r\n    pub timeout_ms: u64,\r\n}\r\n"
        );
    }
}
