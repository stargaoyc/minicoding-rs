//! 有界 `Content-Length` JSON-RPC 2.0 stdio 帧编解码（零新依赖，RFC-0003 Stage 5）。

use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// 单条 LSP 消息体最大字节上限（4 MiB，C-07 防异常语言服务器打爆内存）。
pub const MAX_LSP_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// 单个 HTTP 风格 header 行最大字节上限（8 KiB）。
const MAX_HEADER_LINE_BYTES: usize = 8 * 1024;

/// 向 LSP 子进程 stdin 写入一条 `Content-Length` 帧。
///
/// # Errors
/// 序列化或底层管道写入失败时返回 `std::io::Error`。
pub async fn write_lsp_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    msg: &Value,
) -> std::io::Result<()> {
    let body = serde_json::to_vec(msg)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    writer.write_all(header.as_bytes()).await?;
    writer.write_all(&body).await?;
    writer.flush().await
}

/// 从 LSP 子进程 stdout 读取下一条有界 `Content-Length` 帧；EOF 返回 `Ok(None)`。
///
/// # Errors
/// 帧头缺失、超出 [`MAX_LSP_FRAME_BYTES`] 或 JSON 解析失败时返回 `std::io::Error`。
pub async fn read_lsp_frame<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> std::io::Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    let mut header_line = String::new();
    loop {
        header_line.clear();
        let n = reader.read_line(&mut header_line).await?;
        if n == 0 {
            return Ok(None);
        }
        if header_line.len() > MAX_HEADER_LINE_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "LSP header line exceeds limit",
            ));
        }
        let trimmed = header_line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':')
            && k.trim().eq_ignore_ascii_case("content-length")
        {
            let parsed = v.trim().parse::<usize>().map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("invalid Content-Length: {e}"),
                )
            })?;
            content_length = Some(parsed);
        }
    }

    let len = content_length.ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "missing Content-Length")
    })?;
    if len > MAX_LSP_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("LSP frame {len} bytes exceeds limit {MAX_LSP_FRAME_BYTES}"),
        ));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    let val = serde_json::from_slice(&buf)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    Ok(Some(val))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn lsp_frame_roundtrip_and_oversize_rejected() {
        let mut wire = Vec::new();
        let msg = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"});
        write_lsp_frame(&mut wire, &msg).await.expect("write");

        let mut cursor = tokio::io::BufReader::new(wire.as_slice());
        let decoded = read_lsp_frame(&mut cursor)
            .await
            .expect("read")
            .expect("some");
        assert_eq!(decoded, msg);

        let oversized = format!("Content-Length: {}\r\n\r\n", MAX_LSP_FRAME_BYTES + 1);
        let mut bad = tokio::io::BufReader::new(oversized.as_bytes());
        assert!(read_lsp_frame(&mut bad).await.is_err());
    }
}
