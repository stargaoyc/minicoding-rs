//! 多模态用户输入解析与 Harness 辅助模块。
//!
//! 职责：
//! - 将 [`UserInput`] 中的 `attachments`（图片 / 工作区文件）与 `context_hint` 转换为标准 [`Message`]；
//! - 零外部依赖实现 RFC 4648 Base64 编码（严守 `minicoding-core` 白名单）；
//! - 强校验图片 MIME 白名单与 4 MiB 上限（C-07），文件附件经 C-03 路径沙箱与 C-04 敏感脱敏保护；
//! - 生成紧凑行级 Diff 预览（供权限审批弹窗与 CLI 红绿着色展示，避免盲点 Allow）。

use crate::model::{
    Attachment, ContentBlock, ContextHint, Message, MessageMeta, MessageSource, Role, UserInput,
};
use crate::policy::{redact, resolve_under};
use camino::Utf8Path;
use std::fmt::Write as _;
use time::OffsetDateTime;

/// 单张图片附件最大字节数（4 MiB，C-07 防 OOM / 超大请求体）。
pub const MAX_IMAGE_ATTACHMENT_BYTES: usize = 4 * 1024 * 1024;
/// 单个文件附件最大字节数（128 KiB）。
pub const MAX_FILE_ATTACHMENT_BYTES: usize = 128 * 1024;
/// 允许的图片 MIME 类型白名单（单一事实源，供核心解析与 HTTP/ACP 入口共用）。
pub const ALLOWED_IMAGE_MIMES: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/gif"];

/// 校验图片 MIME 是否在允许的光栅图白名单内（忽略前后空白与大小写，拒绝 SVG 等脚本载体）。
#[must_use]
pub fn is_allowed_image_mime(mime: &str) -> bool {
    let norm = mime.trim().to_ascii_lowercase();
    ALLOWED_IMAGE_MIMES.contains(&norm.as_str())
}

/// 零依赖纯 Rust RFC 4648 标准 Base64 编码器。
#[must_use]
pub fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

/// 零依赖纯 Rust RFC 4648 Base64 解码器（兼容标准 `+`/`/` 与 URL-safe `-`/`_` 字母表及可选 `=` 填充）。
///
/// # Errors
/// 当输入包含非法 Base64 字符、错误填充或无效长度时返回错误描述。
pub fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let mut vals: Vec<u8> = Vec::with_capacity(input.len());
    let mut pad_count = 0usize;
    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            pad_count += 1;
            continue;
        }
        if pad_count > 0 {
            return Err("unexpected Base64 character after padding".to_string());
        }
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return Err(format!("invalid Base64 byte 0x{b:02x}")),
        };
        vals.push(v);
    }
    let rem = vals.len() % 4;
    if rem == 1 || pad_count > 2 || (pad_count > 0 && !(vals.len() + pad_count).is_multiple_of(4)) {
        return Err("invalid Base64 length or padding".to_string());
    }
    let mut out =
        Vec::with_capacity((vals.len() / 4) * 3 + usize::from(rem > 0) * rem.saturating_sub(1));
    let (chunks, tail) = vals.as_chunks::<4>();
    for c in chunks {
        out.push((c[0] << 2) | (c[1] >> 4));
        out.push((c[1] << 4) | (c[2] >> 2));
        out.push((c[2] << 6) | c[3]);
    }
    match tail.len() {
        2 => {
            out.push((tail[0] << 2) | (tail[1] >> 4));
        }
        3 => {
            out.push((tail[0] << 2) | (tail[1] >> 4));
            out.push((tail[1] << 4) | (tail[2] >> 2));
        }
        _ => {}
    }
    Ok(out)
}

/// 将 [`UserInput`]（文本 + 多模态附件 + 上下文提示）安全转换为持久化 [`Message`]。
#[must_use]
pub fn build_user_message_from_input(input: UserInput, workdir: &Utf8Path) -> Message {
    let mut blocks: Vec<ContentBlock> = Vec::with_capacity(1 + input.attachments.len());

    let main_text = match input.context_hint {
        ContextHint::Question => input.text,
        ContextHint::Edit => format!("<context_hint mode=\"edit\" />\n{}", input.text),
        ContextHint::Explore => format!("<context_hint mode=\"explore\" />\n{}", input.text),
    };
    blocks.push(ContentBlock::Text { text: main_text });

    for att in input.attachments {
        match att {
            Attachment::Image { data, mime } => {
                if !is_allowed_image_mime(&mime) {
                    blocks.push(ContentBlock::Text {
                        text: format!("[attachment skipped: unsupported image mime `{mime}`]"),
                    });
                    continue;
                }
                let norm_mime = mime.trim().to_ascii_lowercase();
                if data.len() > MAX_IMAGE_ATTACHMENT_BYTES {
                    blocks.push(ContentBlock::Text {
                        text: format!(
                            "[attachment skipped: image size {} bytes exceeds 4 MiB limit]",
                            data.len()
                        ),
                    });
                    continue;
                }
                blocks.push(ContentBlock::Image {
                    mime: norm_mime,
                    data: encode_base64(&data),
                });
            }
            Attachment::File(rel_path) => {
                blocks.push(ContentBlock::Text {
                    text: load_file_attachment(workdir, &rel_path),
                });
            }
        }
    }

    Message {
        id: ulid::Ulid::new().to_string(),
        role: Role::User,
        content: blocks,
        tool_calls: Vec::new(),
        tool_call_id: None,
        created_at: OffsetDateTime::now_utc(),
        metadata: MessageMeta {
            source: MessageSource::User,
            compressed_range: None,
            ..Default::default()
        },
    }
}

fn load_file_attachment(workdir: &Utf8Path, rel_path: &Utf8Path) -> String {
    let wd_buf = workdir.to_path_buf();
    let resolved = match resolve_under(&wd_buf, rel_path.as_str()) {
        Ok(p) => p,
        Err(e) => {
            return format!("[file attachment `{rel_path}` rejected by path sandbox: {e}]");
        }
    };
    let Ok(meta) = std::fs::metadata(&resolved) else {
        return format!("[file attachment `{rel_path}` not readable]");
    };
    if !meta.is_file() {
        return format!("[file attachment `{rel_path}` skipped: not a regular file]");
    }
    if meta.len() > MAX_FILE_ATTACHMENT_BYTES as u64 {
        return format!(
            "[file attachment `{rel_path}` skipped: {} bytes exceeds 128 KiB limit]",
            meta.len()
        );
    }
    let bytes = {
        use std::io::Read as _;
        let Ok(file) = std::fs::File::open(&resolved) else {
            return format!("[file attachment `{rel_path}` read error]");
        };
        let limit = u64::try_from(MAX_FILE_ATTACHMENT_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
        let mut buf = Vec::with_capacity(MAX_FILE_ATTACHMENT_BYTES.min(32 * 1024));
        if file.take(limit).read_to_end(&mut buf).is_err() {
            return format!("[file attachment `{rel_path}` read error]");
        }
        if buf.len() > MAX_FILE_ATTACHMENT_BYTES {
            return format!("[file attachment `{rel_path}` skipped: exceeds 128 KiB limit]");
        }
        buf
    };
    let Ok(raw) = String::from_utf8(bytes) else {
        return format!("[file attachment `{rel_path}` skipped: binary content]");
    };
    // C-04：同时校验用户输入路径与 canonicalize 后的真实目标路径，防止工作区内 symlink 指向 `.env` 绕过脱敏。
    let sensitive = crate::policy::is_sensitive_path(camino::Utf8Path::new(rel_path.as_str()))
        || crate::policy::is_sensitive_path(&resolved);
    let body = if sensitive { redact(&raw) } else { raw };
    // C-05：转义字面闭合标签与路径属性特殊字符，防止恶意附件提前闭合 `<file_attachment>` 边界。
    let safe_body = crate::util::escape_closing_tag_ci(&body, "</file_attachment>");
    let safe_path = crate::util::sanitize_xml_attr(rel_path.as_str());
    format!("<file_attachment path=\"{safe_path}\">\n{safe_body}\n</file_attachment>")
}

/// 权限弹窗 Hashline 预览单文件读取上限（512 KiB，防大文件阻塞 Tokio worker 或 OOM，C-07）。
const MAX_DIFF_PREVIEW_FILE_BYTES: u64 = 512 * 1024;

/// 为文件修改类工具生成紧凑的行级 Diff 预览（最多 24 行，经 C-04 脱敏），供权限弹窗可视化确认。
#[must_use]
pub fn build_permission_diff_preview(
    tool_name: &str,
    input: &serde_json::Value,
    workdir: &Utf8Path,
) -> Option<String> {
    if !matches!(tool_name, "fs.edit" | "fs.write" | "fs.multiedit") {
        return None;
    }
    let rel = input.get("path").and_then(serde_json::Value::as_str)?;
    let mut lines: Vec<String> = Vec::new();
    let max_lines = 24usize;

    match tool_name {
        "fs.edit" => {
            if let (Some(old), Some(new)) = (
                input.get("old_string").and_then(serde_json::Value::as_str),
                input.get("new_string").and_then(serde_json::Value::as_str),
            ) {
                lines.push(format!("--- a/{rel}"));
                lines.push(format!("+++ b/{rel}"));
                for l in old.lines().take(10) {
                    lines.push(format!("-{l}"));
                }
                for l in new.lines().take(10) {
                    lines.push(format!("+{l}"));
                }
            } else if let (Some(start), Some(new)) = (
                input.get("start_line").and_then(serde_json::Value::as_u64),
                input.get("new_string").and_then(serde_json::Value::as_str),
            ) {
                let end = input
                    .get("end_line")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(start);
                lines.push(format!("@@ {rel}:{start}-{end} (hashline) @@"));
                let wd_buf = workdir.to_path_buf();
                if let Ok(resolved) = resolve_under(&wd_buf, rel)
                    && let Ok(meta) = std::fs::symlink_metadata(&resolved)
                    && !meta.file_type().is_symlink()
                    && meta.is_file()
                    && meta.len() <= MAX_DIFF_PREVIEW_FILE_BYTES
                    && let Ok(disk) = crate::util::read_file_bounded_utf8(
                        resolved.as_std_path(),
                        usize::try_from(MAX_DIFF_PREVIEW_FILE_BYTES).unwrap_or(512 * 1024),
                    )
                {
                    let start_idx = usize::try_from(start.saturating_sub(1)).unwrap_or(0);
                    let end_idx = usize::try_from(end).unwrap_or(start_idx);
                    for l in disk
                        .lines()
                        .skip(start_idx)
                        .take(end_idx.saturating_sub(start_idx).min(8))
                    {
                        lines.push(format!("-{l}"));
                    }
                }
                for l in new.lines().take(10) {
                    lines.push(format!("+{l}"));
                }
            }
        }
        "fs.write" => {
            let content = input.get("content").and_then(serde_json::Value::as_str)?;
            lines.push(format!("+++ b/{rel} ({} bytes)", content.len()));
            for l in content.lines().take(14) {
                lines.push(format!("+{l}"));
            }
        }
        "fs.multiedit" => {
            let edits = input.get("edits").and_then(serde_json::Value::as_array)?;
            lines.push(format!("@@ {rel} ({} edits) @@", edits.len()));
            for (idx, e) in edits.iter().take(4).enumerate() {
                if let Some(old) = e.get("old_string").and_then(serde_json::Value::as_str) {
                    if let Some(first) = old.lines().next() {
                        lines.push(format!("-#{}: {first}", idx + 1));
                    }
                } else if let Some(s) = e.get("start_line").and_then(serde_json::Value::as_u64) {
                    let end = e
                        .get("end_line")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(s);
                    lines.push(format!("@@ edit #{} lines {s}-{end} @@", idx + 1));
                }
                if let Some(new) = e.get("new_string").and_then(serde_json::Value::as_str)
                    && let Some(first) = new.lines().next()
                {
                    lines.push(format!("+#{}: {first}", idx + 1));
                }
            }
        }
        _ => return None,
    }

    if lines.is_empty() {
        return None;
    }
    let truncated = lines.len() > max_lines;
    let mut rendered = String::new();
    for l in lines.into_iter().take(max_lines) {
        let _ = writeln!(rendered, "{l}");
    }
    if truncated {
        rendered.push_str("... (preview truncated)\n");
    }
    Some(redact(rendered.trim_end()))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use camino::Utf8PathBuf;

    #[test]
    fn base64_matches_rfc4648_vectors() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"foobar"), "Zm9vYmFy");

        assert_eq!(decode_base64("").unwrap(), b"");
        assert_eq!(decode_base64("Zg==").unwrap(), b"f");
        assert_eq!(decode_base64("Zg").unwrap(), b"f");
        assert_eq!(decode_base64("Zm8=").unwrap(), b"fo");
        assert_eq!(decode_base64("Zm9v").unwrap(), b"foo");
        assert_eq!(decode_base64("Zm9vYmFy").unwrap(), b"foobar");
        assert_eq!(
            decode_base64("iVBORw==").unwrap(),
            &[0x89, 0x50, 0x4e, 0x47]
        );
        assert!(decode_base64("!!!").is_err());
        assert!(decode_base64("A").is_err());
        assert!(decode_base64("Zg=").is_err());
    }

    #[test]
    fn multimodal_input_encodes_image_redacts_env_and_blocks_escape() {
        let tmp = tempfile::tempdir().unwrap();
        let wd = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
        std::fs::write(tmp.path().join(".env"), "API_KEY=sk-secret-999\n").unwrap();

        let input = UserInput {
            text: "check screenshot and env".into(),
            attachments: vec![
                Attachment::Image {
                    data: vec![0x89, 0x50, 0x4e, 0x47],
                    mime: "image/png".into(),
                },
                Attachment::File(Utf8PathBuf::from(".env")),
                Attachment::File(Utf8PathBuf::from("../outside.txt")),
            ],
            context_hint: ContextHint::Edit,
        };
        let msg = build_user_message_from_input(input, &wd);
        assert_eq!(msg.content.len(), 4);
        assert!(matches!(
            &msg.content[0],
            ContentBlock::Text { text } if text.starts_with("<context_hint mode=\"edit\" />")
        ));
        assert!(matches!(
            &msg.content[1],
            ContentBlock::Image { mime, data } if mime == "image/png" && data == "iVBORw=="
        ));
        if let ContentBlock::Text { text } = &msg.content[2] {
            assert!(text.contains("<file_attachment path=\".env\">"));
            assert!(!text.contains("sk-secret-999"));
        } else {
            panic!("expected file attachment text block");
        }
        if let ContentBlock::Text { text } = &msg.content[3] {
            assert!(text.contains("rejected by path sandbox"));
        } else {
            panic!("expected sandbox rejection block");
        }
    }

    #[test]
    fn diff_preview_formats_and_redacts_secrets() {
        let tmp = tempfile::tempdir().unwrap();
        let wd = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
        let preview = build_permission_diff_preview(
            "fs.edit",
            &serde_json::json!({
                "path": "src/lib.rs",
                "old_string": "let a = 1;",
                "new_string": "let a = 2;\nAPI_KEY=sk-1234567890abcdef"
            }),
            &wd,
        )
        .expect("preview");
        assert!(preview.contains("-let a = 1;"));
        assert!(preview.contains("+let a = 2;"));
        assert!(!preview.contains("sk-1234567890abcdef"));
    }
}
