//! `fs.read`：读取文件内容（支持行范围）。
//!
//! 对敏感文件（`.env`、`credentials`、`*.pem` 等）自动应用脱敏（C-04），
//! 把 `API_KEY=xxx` / `password=xxx` 等字段值替换为 `***`，避免回灌 LLM 上下文。

use crate::util::{resolve_path, truncate_output};
use minicoding_core::model::{SideEffect, ToolError, ToolResult, ToolSchema};
use minicoding_core::provider::BoxFuture;
use minicoding_core::tool::{RenderIntent, Tool, ToolContext};
use serde::Deserialize;
use serde_json::json;

/// 读取文件内容的只读工具。
pub struct FsRead {
    schema: ToolSchema,
}

impl FsRead {
    /// 创建 `fs.read` 工具实例。
    #[must_use]
    pub fn new() -> Self {
        let schema = ToolSchema {
            name: "fs.read".to_string(),
            description:
                "读取文件内容，支持行范围（offset 为起始行索引 0-based，limit 为返回行数）。传入 with_hashes=true 返回文件 checksum 与行锚点哈希视图，供 fs.edit/fs.multiedit 行寻址编辑使用。"
                    .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "文件路径（相对路径基于工作目录解析）。"
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "起始行索引（0-based），默认 0。"
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "返回的最大行数，默认全部。"
                    },
                    "with_hashes": {
                        "type": "boolean",
                        "description": "为 true 时输出 `# checksum:<hash>` 头与 `<line>:<4-hex>| <text>` 视图，用于 Hashline 行寻址编辑（默认 false）。"
                    }
                },
                "required": ["path"]
            }),
        };
        Self { schema }
    }
}

impl Default for FsRead {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Deserialize)]
struct ReadInput {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
    #[serde(default)]
    with_hashes: bool,
}

/// 有界读取文件全部字节（最多 `max_read_bytes + 1` 字节，关闭 `metadata()` 到读盘之间的 TOCTOU OOM 窗口，C-07）。
///
/// 返回 `Ok(Some(bytes))` 表示完整读入且未超限；返回 `Ok(None)` 表示文件超过 `max_read_bytes`。
async fn read_file_bytes_bounded(
    path: &camino::Utf8Path,
    raw_path: &str,
    max_read_bytes: usize,
) -> Result<Option<Vec<u8>>, ToolError> {
    use tokio::io::AsyncReadExt;
    if let Ok(meta) = tokio::fs::metadata(path).await
        && meta.len() > max_read_bytes as u64
    {
        return Ok(None);
    }
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => ToolError::NotFound(raw_path.to_string()),
            _ => ToolError::Io(e),
        })?;
    let limit = u64::try_from(max_read_bytes.saturating_add(1)).unwrap_or(u64::MAX);
    let mut buf = Vec::with_capacity(max_read_bytes.min(64 * 1024));
    file.take(limit)
        .read_to_end(&mut buf)
        .await
        .map_err(ToolError::Io)?;
    if buf.len() > max_read_bytes {
        return Ok(None);
    }
    Ok(Some(buf))
}

impl Tool for FsRead {
    fn name(&self) -> &'static str {
        "fs.read"
    }

    fn schema(&self) -> &ToolSchema {
        &self.schema
    }

    fn side_effect(&self) -> SideEffect {
        SideEffect::None
    }

    fn execute(
        &self,
        input: serde_json::Value,
        ctx: &ToolContext,
    ) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
        let workdir = ctx.workdir.clone();
        let max_output_bytes = ctx.max_output_bytes;
        // 读取上限来自 RuntimeConfig.tools 接线
        let max_read_bytes = ctx.max_read_bytes;
        Box::pin(async move {
            let args: ReadInput = serde_json::from_value(input)
                .map_err(|e| ToolError::InvalidInput(e.to_string()))?;
            let path = resolve_path(&workdir, &args.path)?;

            // 有界读取：若文件超过单次全量读上限（含 metadata 后并发暴涨的 TOCTOU 窗口），
            // 当调用方显式指定 offset/limit 且未启用 with_hashes 时走有界流式按行切片读取；
            // 否则直接拒绝并引导分段读取（C-07）。
            let Some(bytes) = read_file_bytes_bounded(&path, &args.path, max_read_bytes).await?
            else {
                if (args.offset.is_some() || args.limit.is_some()) && !args.with_hashes {
                    let offset = args.offset.unwrap_or(0);
                    let limit = args.limit.unwrap_or(200);
                    let segment = read_large_file_segment(
                        &path,
                        &args.path,
                        offset,
                        limit,
                        max_read_bytes,
                        max_output_bytes,
                    )
                    .await?;
                    return Ok(segment);
                }
                let actual_len = tokio::fs::metadata(&path).await.map_or(0, |m| m.len());
                return Err(ToolError::Io(std::io::Error::other(format!(
                    "file too large: {actual_len} bytes > limit {max_read_bytes} bytes; \
                     use offset/limit (without with_hashes) to read in segments"
                ))));
            };

            //  可读性修复：二进制文件（.crate/.tar.gz/.so 等）直接 read_to_string
            // 会得到乱码字节流（无效 UTF-8 被替换为 U+FFFD），此前整屏乱码。改为
            // 检测并返回明确提示（带文件大小），不再回灌乱码内容（C-07 输出边界）。
            let content = match std::str::from_utf8(&bytes) {
                Ok(s) => s.to_string(),
                Err(_) => {
                    return Ok(ToolResult::err_text(format!(
                        "文件是二进制（非 UTF-8 文本，{} 字节）：无法直接读取，\
                         请改用 shell 命令（如 `file`/`xxd`）分析",
                        bytes.len()
                    )));
                }
            };

            let offset = args.offset.unwrap_or(0);
            let limit = args.limit.unwrap_or(usize::MAX);

            // 敏感文件在格式化与哈希计算前先整体脱敏（C-04）：同时校验用户输入路径与 canonicalize 后路径，
            // 防止 `.env` 符号链接指向普通文件名时漏脱敏。
            let sensitive =
                is_sensitive_path(camino::Utf8Path::new(&args.path)) || is_sensitive_path(&path);
            let (safe_content, was_redacted) = if sensitive {
                let redacted = minicoding_core::policy::redact(&content);
                let changed = redacted != content;
                tracing::debug!(
                    path = %path,
                    redacted = changed,
                    "fs.read 应用脱敏（敏感文件）"
                );
                (redacted, changed)
            } else {
                (content, false)
            };

            let out = if args.with_hashes {
                let view = crate::fs::hashline::format_hashline_view(&safe_content, offset, limit);
                if was_redacted {
                    // 敏感文件含脱敏密钥时，脱敏视图的 checksum 与磁盘原文不一致：提前显式告知模型改用
                    // `old_string`/`new_string` 编辑非密钥行，避免陷入 `E_STALE_CHECKSUM` 死循环（同时守住 C-04）。
                    format!(
                        "# note: sensitive values redacted; Hashline checksum reflects redacted view and will not match disk — edit non-secret lines with `old_string`/`new_string` instead of Hashline mode\n{view}"
                    )
                } else {
                    view
                }
            } else {
                safe_content
                    .lines()
                    .skip(offset)
                    .take(limit)
                    .collect::<Vec<_>>()
                    .join("\n")
            };

            let (text, truncated) = truncate_output(out, max_output_bytes);
            let bytes = text.len();
            let mut result = ToolResult::ok_text(text);
            result.metadata.truncated = truncated;
            result.metadata.bytes = bytes;
            Ok(result)
        })
    }

    /// 渲染意图：文件内容 → 代码片段（未知语言）。不提供
    /// `output_schema`（自由文本，：仅 JSON 输出工具提供）。
    fn render_output(&self, result: &ToolResult) -> RenderIntent {
        match &result.content {
            minicoding_core::model::ToolContent::Text(text) => RenderIntent::Code {
                lang: None,
                content: text.clone(),
            },
            _ => RenderIntent::default_for(result),
        }
    }
}

/// 从异步 `BufRead` 有界读取单行（至多读取 `max_line_bytes + 1` 字节），
/// 防止无换行符的巨型压缩 JSON / 二进制文件把整文件读入内存引发 OOM（C-07）。
///
/// 返回 `Ok(LineRead::Eof)` 表示 EOF，`Ok(LineRead::TooLong)` 表示单行超过上限，
/// `Ok(LineRead::Line(n))` 表示读入 `n` 字节并写入 `out`。
enum LineRead {
    Eof,
    Line(usize),
    TooLong,
}

async fn read_line_capped<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_line_bytes: usize,
) -> std::io::Result<LineRead> {
    use tokio::io::AsyncBufReadExt;
    out.clear();
    let mut total = 0usize;
    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            return Ok(if total == 0 {
                LineRead::Eof
            } else {
                LineRead::Line(total)
            });
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total.saturating_add(take) > max_line_bytes {
                reader.consume(take);
                return Ok(LineRead::TooLong);
            }
            out.extend_from_slice(&buf[..take]);
            reader.consume(take);
            total = total.saturating_add(take);
            return Ok(LineRead::Line(total));
        }
        let len = buf.len();
        if total.saturating_add(len) > max_line_bytes {
            return Ok(LineRead::TooLong);
        }
        out.extend_from_slice(buf);
        reader.consume(len);
        total = total.saturating_add(len);
    }
}

/// 对超过 `max_read_bytes` 的大文件按行流式读取 `[offset, offset + limit)` 片段，
/// 严格控制单行与累计读取字节数防 OOM（C-07），并保持 UTF-8 校验与敏感文件 C-04 脱敏一致。
async fn read_large_file_segment(
    path: &camino::Utf8Path,
    display_path: &str,
    offset: usize,
    limit: usize,
    max_read_bytes: usize,
    max_output_bytes: usize,
) -> Result<ToolResult, ToolError> {
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => ToolError::NotFound(display_path.to_string()),
            _ => ToolError::Io(e),
        })?;
    let mut reader = tokio::io::BufReader::new(file);
    let mut raw_line = Vec::new();
    let mut selected: Vec<String> = Vec::new();
    let mut line_idx = 0usize;
    let mut collected_bytes = 0usize;
    let mut scanned_bytes = 0usize;
    // 流式扫描上限：允许向前跳过最多 `max_read_bytes * 8`（下限 16 MiB），防恶意巨型文件长时间空转
    let scan_cap = max_read_bytes.saturating_mul(8).max(16 * 1024 * 1024);
    // 单行硬上限：防无换行符的巨型压缩文件/二进制文件击穿内存（C-07）
    let per_line_cap = max_output_bytes.clamp(64 * 1024, 1024 * 1024);
    let sensitive =
        is_sensitive_path(camino::Utf8Path::new(display_path)) || is_sensitive_path(path);
    let mut in_pem_block = false;

    while selected.len() < limit {
        let n = match read_line_capped(&mut reader, &mut raw_line, per_line_cap)
            .await
            .map_err(ToolError::Io)?
        {
            LineRead::Eof => break,
            LineRead::TooLong => {
                return Ok(ToolResult::err_text(format!(
                    "第 {} 行超过单行安全读取上限（{per_line_cap} 字节，疑似压缩单行或二进制文件）：无法按行读取，请改用 shell 工具切片分析",
                    line_idx + 1
                )));
            }
            LineRead::Line(n) => n,
        };
        scanned_bytes = scanned_bytes.saturating_add(n);
        if scanned_bytes > scan_cap && selected.is_empty() {
            return Err(ToolError::Io(std::io::Error::other(format!(
                "file offset {offset} exceeds streaming scan budget ({scan_cap} bytes)"
            ))));
        }
        if raw_line.ends_with(b"\n") {
            raw_line.pop();
            if raw_line.ends_with(b"\r") {
                raw_line.pop();
            }
        }
        let Ok(line_str) = std::str::from_utf8(&raw_line) else {
            return Ok(ToolResult::err_text(format!(
                "文件是二进制（非 UTF-8 文本，位于第 {} 行）：无法直接读取，请改用 shell 命令（如 `file`/`xxd`）分析",
                line_idx + 1
            )));
        };
        if line_idx >= offset {
            let safe_line = if sensitive {
                redact_streaming_pem_line(line_str, &mut in_pem_block)
            } else {
                line_str.to_string()
            };
            collected_bytes = collected_bytes.saturating_add(safe_line.len() + 1);
            selected.push(safe_line);
            if collected_bytes > max_output_bytes {
                break;
            }
        } else if sensitive {
            advance_pem_block_state(line_str, &mut in_pem_block);
        }
        line_idx += 1;
    }

    let (text, truncated) = truncate_output(selected.join("\n"), max_output_bytes);
    let bytes = text.len();
    let mut result = ToolResult::ok_text(text);
    result.metadata.truncated = truncated;
    result.metadata.bytes = bytes;
    Ok(result)
}

/// 在单行文本中定位 PEM/OpenSSH 私钥的 `BEGIN` 或 `END` 标记。
fn find_pem_marker(line: &str, prefix: &str) -> Option<(usize, usize)> {
    const SUFFIX: &str = "PRIVATE KEY-----";
    let mut search_from = 0;
    while let Some(rel_start) = line[search_from..].find(prefix) {
        let start = search_from + rel_start;
        let after_prefix = start + prefix.len();
        if let Some(rel_end) = line[after_prefix..].find(SUFFIX) {
            let label = &line[after_prefix..after_prefix + rel_end];
            if label
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b' ')
            {
                return Some((start, after_prefix + rel_end + SUFFIX.len()));
            }
        }
        search_from = after_prefix;
    }
    None
}

/// 流式跳过 `offset` 之前的敏感文件行时，仅维护 PEM 私钥块状态（零正则开销）。
fn advance_pem_block_state(line: &str, in_pem_block: &mut bool) {
    if !line.contains("PRIVATE KEY-----") {
        return;
    }
    let mut rest = line;
    loop {
        if *in_pem_block {
            if let Some((_, end_after)) = find_pem_marker(rest, "-----END ") {
                *in_pem_block = false;
                rest = &rest[end_after..];
            } else {
                break;
            }
        } else if let Some((_, beg_after)) = find_pem_marker(rest, "-----BEGIN ") {
            *in_pem_block = true;
            rest = &rest[beg_after..];
        } else {
            break;
        }
    }
}

/// 流式脱敏敏感文件单行，跨行追踪 PEM/OpenSSH 私钥块以防 `BEGIN` 位于 `offset` 之前时漏脱敏（C-04）。
fn redact_streaming_pem_line(line: &str, in_pem_block: &mut bool) -> String {
    let mut out = String::new();
    let mut rest = line;
    loop {
        if *in_pem_block {
            if let Some((end_start, end_after)) = find_pem_marker(rest, "-----END ") {
                if end_start > 0 {
                    out.push_str("***\n");
                }
                out.push_str(&rest[end_start..end_after]);
                *in_pem_block = false;
                rest = &rest[end_after..];
                if rest.is_empty() {
                    break;
                }
            } else {
                out.push_str("***");
                break;
            }
        } else if let Some((beg_start, beg_after)) = find_pem_marker(rest, "-----BEGIN ") {
            out.push_str(&minicoding_core::policy::redact(&rest[..beg_start]));
            out.push_str(&rest[beg_start..beg_after]);
            *in_pem_block = true;
            rest = &rest[beg_after..];
            if rest.trim().is_empty() {
                break;
            }
            out.push('\n');
        } else {
            out.push_str(&minicoding_core::policy::redact(rest));
            break;
        }
    }
    out
}

/// 判断路径是否为敏感文件（应脱敏）——委托 `fs::is_sensitive_path`（共享）。
fn is_sensitive_path(path: &camino::Utf8Path) -> bool {
    crate::fs::is_sensitive_path(path)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use camino::Utf8Path;

    #[test]
    fn env_file_is_sensitive() {
        assert!(is_sensitive_path(Utf8Path::new(".env")));
        assert!(is_sensitive_path(Utf8Path::new("/home/user/.env")));
        assert!(is_sensitive_path(Utf8Path::new("project/.env.local")));
    }

    #[test]
    fn credentials_file_is_sensitive() {
        assert!(is_sensitive_path(Utf8Path::new("credentials")));
        assert!(is_sensitive_path(Utf8Path::new(
            "/home/user/.minicoding/credentials"
        )));
        assert!(is_sensitive_path(Utf8Path::new("creds")));
    }

    #[test]
    fn pem_key_files_are_sensitive() {
        assert!(is_sensitive_path(Utf8Path::new("server.pem")));
        assert!(is_sensitive_path(Utf8Path::new("id_rsa.key")));
        assert!(is_sensitive_path(Utf8Path::new("cert.pfx")));
        assert!(is_sensitive_path(Utf8Path::new("keystore.p12")));
    }

    #[test]
    fn keyword_files_are_sensitive() {
        assert!(is_sensitive_path(Utf8Path::new("my_secret.toml")));
        assert!(is_sensitive_path(Utf8Path::new("password.txt")));
        assert!(is_sensitive_path(Utf8Path::new("api_token.json")));
        // 大小写不敏感
        assert!(is_sensitive_path(Utf8Path::new("SECRET_CONFIG")));
    }

    #[test]
    fn normal_files_not_sensitive() {
        assert!(!is_sensitive_path(Utf8Path::new("README.md")));
        assert!(!is_sensitive_path(Utf8Path::new("src/main.rs")));
        assert!(!is_sensitive_path(Utf8Path::new("Cargo.toml")));
        assert!(!is_sensitive_path(Utf8Path::new("config.yaml")));
    }

    // `fs.read` execute 路径测试（覆盖率补全）。
    use minicoding_core::model::ToolContent;
    use minicoding_core::tool::ToolContext;
    use tempfile::tempdir;

    fn make_ctx(workdir: &camino::Utf8Path) -> ToolContext {
        ToolContext::new(workdir.to_owned(), "test-session".to_string())
    }

    /// 提取 `ToolResult` 文本内容（测试辅助）。
    fn result_text(result: &ToolResult) -> &str {
        match &result.content {
            ToolContent::Text(t) => t,
            _ => "",
        }
    }

    #[tokio::test]
    async fn execute_reads_file_content() {
        let dir = tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(dir.path().to_owned()).unwrap();
        let file_path = workdir.join("test.txt");
        tokio::fs::write(file_path.as_std_path(), "line1\nline2\nline3\n")
            .await
            .unwrap();

        let tool = FsRead::new();
        let input = serde_json::json!({"path": "test.txt"});
        let result = tool.execute(input, &make_ctx(&workdir)).await.unwrap();
        assert!(!result.is_error);
        let text = result_text(&result);
        assert!(text.contains("line1"));
        assert!(text.contains("line2"));
        assert!(text.contains("line3"));
    }

    #[tokio::test]
    async fn execute_reads_absolute_path() {
        let dir = tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(dir.path().to_owned()).unwrap();
        let file_path = workdir.join("abs.txt");
        tokio::fs::write(file_path.as_std_path(), "absolute path content")
            .await
            .unwrap();

        let tool = FsRead::new();
        let input = serde_json::json!({"path": file_path.as_str()});
        let result = tool.execute(input, &make_ctx(&workdir)).await.unwrap();
        assert!(result_text(&result).contains("absolute path content"));
    }

    #[tokio::test]
    async fn execute_returns_not_found_for_missing_file() {
        let dir = tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(dir.path().to_owned()).unwrap();

        let tool = FsRead::new();
        let input = serde_json::json!({"path": "does_not_exist.txt"});
        let result = tool.execute(input, &make_ctx(&workdir)).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, ToolError::NotFound(_)));
    }

    #[tokio::test]
    async fn execute_returns_invalid_input_for_missing_path_field() {
        let dir = tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(dir.path().to_owned()).unwrap();

        let tool = FsRead::new();
        let input = serde_json::json!({"offset": 0});
        let result = tool.execute(input, &make_ctx(&workdir)).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput(_)));
    }

    #[tokio::test]
    async fn execute_with_offset_and_limit_returns_subset() {
        let dir = tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(dir.path().to_owned()).unwrap();
        let file_path = workdir.join("lines.txt");
        let content = "l0\nl1\nl2\nl3\nl4\nl5\n";
        tokio::fs::write(file_path.as_std_path(), content)
            .await
            .unwrap();

        let tool = FsRead::new();
        // 从第 2 行（0-based offset=2）取 2 行
        let input = serde_json::json!({"path": "lines.txt", "offset": 2, "limit": 2});
        let result = tool.execute(input, &make_ctx(&workdir)).await.unwrap();
        let text = result_text(&result);
        assert!(text.contains("l2"));
        assert!(text.contains("l3"));
        assert!(!text.contains("l0"));
        assert!(!text.contains("l4"));
    }

    #[tokio::test]
    async fn execute_with_offset_beyond_end_returns_empty() {
        let dir = tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(dir.path().to_owned()).unwrap();
        let file_path = workdir.join("small.txt");
        tokio::fs::write(file_path.as_std_path(), "only one line\n")
            .await
            .unwrap();

        let tool = FsRead::new();
        // offset 远超行数
        let input = serde_json::json!({"path": "small.txt", "offset": 100});
        let result = tool.execute(input, &make_ctx(&workdir)).await.unwrap();
        assert_eq!(result_text(&result), "");
    }

    #[tokio::test]
    async fn execute_redacts_sensitive_env_file() {
        let dir = tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(dir.path().to_owned()).unwrap();
        let file_path = workdir.join(".env");
        tokio::fs::write(
            file_path.as_std_path(),
            "API_KEY=sk-secret-12345\nPASSWORD=mypass\n",
        )
        .await
        .unwrap();

        let tool = FsRead::new();
        let input = serde_json::json!({"path": ".env"});
        let result = tool.execute(input, &make_ctx(&workdir)).await.unwrap();
        let text = result_text(&result);
        // 敏感字段值应被脱敏（不直接出现在输出中）
        assert!(!text.contains("sk-secret-12345"));
        assert!(!text.contains("mypass"));
    }

    #[tokio::test]
    async fn execute_truncates_large_output() {
        let dir = tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(dir.path().to_owned()).unwrap();
        let file_path = workdir.join("large.txt");
        // 写入远超 max_output_bytes 的内容
        let large_content = "x".repeat(10 * 1024);
        tokio::fs::write(file_path.as_std_path(), &large_content)
            .await
            .unwrap();

        let mut ctx = make_ctx(&workdir);
        ctx.max_output_bytes = 1024; // 1KB 上限
        let tool = FsRead::new();
        let input = serde_json::json!({"path": "large.txt"});
        let result = tool.execute(input, &ctx).await.unwrap();
        // 应被截断（truncated 标志为 true，且文本长度不超过上限）
        assert!(result.metadata.truncated, "should be truncated");
        assert!(result_text(&result).len() <= 1024);
    }

    #[tokio::test]
    async fn execute_metadata_includes_byte_count() {
        let dir = tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(dir.path().to_owned()).unwrap();
        let file_path = workdir.join("bytes.txt");
        tokio::fs::write(file_path.as_std_path(), "hello")
            .await
            .unwrap();

        let tool = FsRead::new();
        let input = serde_json::json!({"path": "bytes.txt"});
        let result = tool.execute(input, &make_ctx(&workdir)).await.unwrap();
        assert_eq!(result.metadata.bytes, 5); // "hello" = 5 bytes
        assert!(!result.metadata.truncated);
    }

    #[test]
    fn fs_read_default_equals_new() {
        let a = FsRead::new();
        let b = FsRead::default();
        assert_eq!(a.name(), b.name());
        assert_eq!(a.schema().name, b.schema().name);
    }

    #[test]
    fn fs_read_side_effect_is_none() {
        let tool = FsRead::new();
        assert_eq!(tool.side_effect(), SideEffect::None);
        assert!(tool.is_read_only());
    }

    #[test]
    fn render_output_projects_text_to_code() {
        // fs.read 文本内容 → Code 渲染（灵感语言未知）。
        let tool = FsRead::new();
        let result = ToolResult::ok_text("fn main() {\n}");
        match tool.render_output(&result) {
            RenderIntent::Code { lang, content } => {
                assert_eq!(lang, None);
                assert_eq!(content, "fn main() {\n}");
            }
            other => panic!("expected Code, got {other:?}"),
        }
    }

    #[test]
    fn render_output_non_text_falls_back_to_default() {
        // 非文本内容（如 JSON）走默认路径，保持行为与前一致。
        let tool = FsRead::new();
        let result = ToolResult::ok_json(serde_json::json!({"unexpected": true}));
        assert!(matches!(
            tool.render_output(&result),
            RenderIntent::Json { .. }
        ));
    }

    #[tokio::test]
    async fn large_file_allows_streaming_offset_limit_and_redacts_sensitive() {
        let dir = tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(dir.path().to_owned()).unwrap();
        let mut lines = Vec::new();
        for i in 0..30 {
            lines.push(format!(
                "line-{i:02} API_KEY=sk-secret-1234567890abcdef padding"
            ));
        }
        let body = lines.join("\n");
        tokio::fs::write(workdir.join(".env").as_std_path(), &body)
            .await
            .unwrap();

        let mut ctx = make_ctx(&workdir);
        ctx.max_read_bytes = 128; // 小于文件体积，强制走流式分段分支
        let tool = FsRead::new();

        // 不带 offset/limit 拒绝整文件读取
        let err = tool
            .execute(serde_json::json!({"path": ".env"}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("file too large"));

        // 显式 offset/limit 流式分段读取成功且敏感内容脱敏
        let res = tool
            .execute(
                serde_json::json!({"path": ".env", "offset": 5, "limit": 3}),
                &ctx,
            )
            .await
            .expect("streaming segment should succeed");
        let text = result_text(&res);
        assert!(
            text.contains("line-05") && text.contains("line-07"),
            "{text}"
        );
        assert!(
            !text.contains("line-04") && !text.contains("line-08"),
            "{text}"
        );
        assert!(!text.contains("sk-secret-1234567890abcdef"), "{text}");
    }

    #[tokio::test]
    async fn large_file_streaming_rejects_unbounded_single_line_without_oom() {
        let dir = tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(dir.path().to_owned()).unwrap();
        // 写入 96 KiB 无换行单行文件（大于 per_line_cap=64 KiB）
        let huge_single_line = "a".repeat(96 * 1024);
        tokio::fs::write(
            workdir.join("minified.json").as_std_path(),
            &huge_single_line,
        )
        .await
        .unwrap();

        let mut ctx = make_ctx(&workdir);
        ctx.max_read_bytes = 1024;
        ctx.max_output_bytes = 32 * 1024;
        let tool = FsRead::new();

        let res = tool
            .execute(
                serde_json::json!({"path": "minified.json", "offset": 0, "limit": 5}),
                &ctx,
            )
            .await
            .expect("should return bounded error ToolResult instead of OOM");
        assert!(res.is_error, "oversized single line must report error");
        assert!(result_text(&res).contains("单行安全读取上限"));
    }

    #[tokio::test]
    async fn large_file_streaming_redacts_pem_block_spanning_offset() {
        let dir = tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(dir.path().to_owned()).unwrap();
        let mut content = String::new();
        for i in 0..3 {
            content.push_str(&format!("header-{i}\n"));
        }
        content.push_str("-----BEGIN RSA PRIVATE KEY-----\n");
        content.push_str("MIIEowIBAAKCAQEASECRETBODYLINE1\n");
        content.push_str("MIIEowIBAAKCAQEASECRETBODYLINE2\n");
        content.push_str("INLINELEAK-----END RSA PRIVATE KEY-----\n");
        content.push_str("after-key-plain\n");
        content.push_str(&"padding-line\n".repeat(120));
        tokio::fs::write(workdir.join("server.pem").as_std_path(), &content)
            .await
            .unwrap();

        let mut ctx = make_ctx(&workdir);
        ctx.max_read_bytes = 512;
        let tool = FsRead::new();

        // offset=4 starts inside the PEM body (after BEGIN on line index 3)
        let res = tool
            .execute(
                serde_json::json!({"path": "server.pem", "offset": 4, "limit": 4}),
                &ctx,
            )
            .await
            .expect("streaming PEM segment should succeed");
        let text = result_text(&res);
        assert!(!text.contains("SECRETBODYLINE1"), "{text}");
        assert!(!text.contains("SECRETBODYLINE2"), "{text}");
        assert!(!text.contains("INLINELEAK"), "{text}");
        assert!(text.contains("***"), "{text}");
        assert!(text.contains("-----END RSA PRIVATE KEY-----"), "{text}");
        assert!(text.contains("after-key-plain"), "{text}");
    }

    #[test]
    fn streaming_pem_redaction_separates_inline_body_with_newline() {
        let mut in_pem = false;
        let single = redact_streaming_pem_line(
            "-----BEGIN RSA PRIVATE KEY-----INLINEKEYBODY-----END RSA PRIVATE KEY-----",
            &mut in_pem,
        );
        assert!(!in_pem);
        assert_eq!(
            single,
            "-----BEGIN RSA PRIVATE KEY-----\n***\n-----END RSA PRIVATE KEY-----"
        );

        let split_begin = redact_streaming_pem_line(
            "-----BEGIN OPENSSH PRIVATE KEY-----TRAILING_SECRET_ON_BEGIN_LINE",
            &mut in_pem,
        );
        assert!(in_pem);
        assert_eq!(split_begin, "-----BEGIN OPENSSH PRIVATE KEY-----\n***");
    }
}
