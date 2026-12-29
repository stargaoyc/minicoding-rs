//! 流式请求统一管道——发送 → 状态检查 → SSE 解码 → `Delta` 映射。
//!
//! 纯 `OpenAI` 协议栈（`/v1/chat/completions` 与 `/v1/responses`）的 `chat_stream` 共享同一骨架：
//! POST → 非成功状态映射为错误（429 尊重 `Retry-After`）→ SSE 事件流
//! → 逐事件 JSON 解析为 `Vec<Delta>`。本模块抽取该骨架，provider 仅保留
//! 差异点：URL/headers 构造与 `parse_chunk` 映射函数。

use futures::StreamExt;
use minicoding_core::model::LlmError;
use minicoding_core::provider::{BoxStream, Delta};
use reqwest::header::HeaderMap;

/// 非 2xx 错误响应体最大读取字节数（64 KiB，防上游反代返回巨型 HTML 错误页撑爆内存，C-07）。
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// 有界读取错误响应体，修剪截断尾部半截 UTF-8 并做 C-04 脱敏（防上游反代回显密钥）。
async fn read_error_body_capped(resp: reqwest::Response) -> String {
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::new();
    let mut truncated = false;
    while let Some(chunk) = stream.next().await {
        let Ok(bytes) = chunk else { break };
        let remain = MAX_ERROR_BODY_BYTES.saturating_sub(buf.len());
        if remain == 0 {
            truncated = true;
            break;
        }
        let take = remain.min(bytes.len());
        buf.extend_from_slice(&bytes[..take]);
        if take < bytes.len() {
            truncated = true;
            break;
        }
    }
    let valid_len = minicoding_core::util::trim_incomplete_utf8_tail_len(&buf, truncated);
    let raw = String::from_utf8_lossy(&buf[..valid_len]);
    let mut text = minicoding_core::policy::redact(&raw);
    if truncated {
        text.push_str("...[error body truncated]");
    }
    text
}

/// 发送流式请求并做状态检查。
///
/// 非 2xx 响应统一走 `on_error(status, body, headers)` 构造错误（解析 `Retry-After` 等限流头）。
pub(crate) async fn send_and_check(
    request: reqwest::RequestBuilder,
    on_error: impl Fn(u16, String, &HeaderMap) -> LlmError,
) -> Result<reqwest::Response, LlmError> {
    let resp = request
        .send()
        .await
        .map_err(|e| LlmError::Network(e.to_string()))?;

    let status = resp.status();
    if !status.is_success() {
        let headers = resp.headers().clone();
        let body_text = read_error_body_capped(resp).await;
        return Err(on_error(status.as_u16(), body_text, &headers));
    }
    Ok(resp)
}

/// 将 SSE data payload 流逐条解析为可报错的 [`Delta`] 流。
///
/// 允许 `parse` 将流内结构化错误事件（如 `OpenAI` / `OpenRouter` / Responses API
/// `response.failed` / `error`）直接映射为 `Err(LlmError)`，供 `RetryProvider`、
/// `FallbackProvider` 与 `force_compress` 感知并恢复。
pub(crate) fn lines_to_deltas_fallible(
    lines: BoxStream<'static, Result<String, LlmError>>,
    mut parse: impl FnMut(&serde_json::Value) -> Vec<Result<Delta, LlmError>> + Send + 'static,
) -> BoxStream<'static, Result<Delta, LlmError>> {
    Box::pin(lines.flat_map(move |ev| {
        let items: Vec<Result<Delta, LlmError>> = match ev {
            Ok(data) => match serde_json::from_str::<serde_json::Value>(&data) {
                Ok(json) => parse(&json),
                Err(e) => vec![Err(LlmError::Parse(e.to_string()))],
            },
            Err(e) => vec![Err(e)],
        };
        futures::stream::iter(items)
    }))
}
