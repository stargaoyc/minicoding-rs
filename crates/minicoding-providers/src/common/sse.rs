//! 通用 SSE（Server-Sent Events）解析器（3 共享）。
//!
//! [`SseStream`] 消费底层字节流，按空行切分事件（支持
//! `\n\n` / `\r\n\r\n` / `\r\r` 三种行尾，见 [`SseStream::take_event`]），
//! 提取 `data:` 行拼接为 payload 字符串后逐个 yield。不解析 JSON（由各
//! provider 自行解析），不处理 `[DONE]` 哨兵（`OpenAI` 在消费侧判断；
//! Anthropic 用 `message_stop` 事件终止）。
//!
//! 设计依据：`design.md` §4.3 SSE 解析、`rules.md` C-12（事件流解析容错）。

use std::pin::Pin;
use std::task::{Context, Poll};

use futures::stream::{Stream, StreamExt};
use minicoding_core::model::LlmError;

/// 底层字节流类型（`reqwest::Response::bytes_stream` 转换后）。
pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Vec<u8>, reqwest::Error>> + Send>>;

/// SSE 缓冲字节上限（16 MiB）。
///
/// 缓冲无上限时，恶意/异常服务端可持续发送不含事件边界（空行）的字节流，
/// 内存无限增长直至 OOM。超限即 fail-closed：返回解析错误并终止流。
const MAX_BUFFER_BYTES: usize = 16 * 1024 * 1024;

/// SSE 解析流：yield 事件的 `data` payload 字符串。
pub struct SseStream {
    inner: ByteStream,
    /// 字节缓冲区（非 String）：避免 chunk 边界切断 UTF-8 字符导致 `from_utf8_lossy` 产生乱码。
    /// 仅在事件边界（空行）进行 UTF-8 解码，保证跨 chunk 的多字节字符正确拼接。
    buffer: Vec<u8>,
    /// 已消费字节游标（均摊 O(1) 替代每条事件 `drain(..end)` 的 O(K²) 内存左移）。
    read_pos: usize,
    /// 增量边界扫描游标（相对 `buffer[0]`，避免大事件分片到达时反复从头扫描导致 O(N²) 退化）。
    scan_offset: usize,
    done: bool,
    /// 缓冲超限熔断标记（fail-closed：置位后后续 poll 一律终止流，
    /// 防止消费端继续 poll 时缓冲继续增长）。
    overflowed: bool,
}

impl SseStream {
    /// 构造 SSE 解析器。
    #[must_use]
    pub fn new(inner: ByteStream) -> Self {
        Self {
            inner,
            buffer: Vec::new(),
            read_pos: 0,
            scan_offset: 0,
            done: false,
            overflowed: false,
        }
    }

    /// 当已消费前缀达到阈值或全部消费完时压缩缓冲区（均摊 O(1)）。
    fn compact_buffer_if_needed(&mut self) {
        if self.read_pos == 0 {
            return;
        }
        if self.read_pos >= self.buffer.len() {
            self.buffer.clear();
            self.read_pos = 0;
            self.scan_offset = 0;
        } else if self.read_pos >= 4096 {
            self.buffer.drain(..self.read_pos);
            self.scan_offset = self.scan_offset.saturating_sub(self.read_pos);
            self.read_pos = 0;
        }
    }

    /// 从 buffer 取出一个完整事件（以空行分隔，支持三种行尾），返回原始事件文本。
    fn take_event(&mut self) -> Option<String> {
        let Some((pos, sep_len)) = self.find_event_boundary() else {
            // 下次 chunk 到达时只需回退最多 3 字节即可覆盖跨 chunk 的 `\r\n\r\n` 边界。
            self.scan_offset = self.buffer.len().saturating_sub(3).max(self.read_pos);
            return None;
        };
        let end = pos + sep_len;
        // 事件边界解码：完整事件的字节序列应是有效 UTF-8
        let text = String::from_utf8_lossy(&self.buffer[self.read_pos..end]).into_owned();
        self.read_pos = end;
        self.scan_offset = end;
        self.compact_buffer_if_needed();
        Some(text)
    }

    /// 单遍查找事件边界（空行）位置与分隔符长度：`\n\n` / `\r\r` / `\r\n\r\n` 中最早出现者。
    fn find_event_boundary(&self) -> Option<(usize, usize)> {
        let buf = &self.buffer;
        let mut i = self.scan_offset.max(self.read_pos);
        while i + 1 < buf.len() {
            match buf[i] {
                b'\n' if buf[i + 1] == b'\n' => return Some((i, 2)),
                b'\r' => {
                    if buf[i + 1] == b'\r' {
                        return Some((i, 2));
                    }
                    if i + 3 < buf.len()
                        && buf[i + 1] == b'\n'
                        && buf[i + 2] == b'\r'
                        && buf[i + 3] == b'\n'
                    {
                        return Some((i, 4));
                    }
                }
                _ => {}
            }
            i += 1;
        }
        None
    }

    /// 从单个事件提取 `data:` payload（多行 `data:` 拼接为 `\n`）。
    /// 无 `data:` 行返回 `None`（如纯 `event:` 行或心跳）。
    fn extract_data(event: &str) -> Option<String> {
        // 快速路径：不含 `\r` 时零拷贝直扫，避免为每条事件额外分配 2 份 String。
        let normalized: std::borrow::Cow<'_, str> = if event.contains('\r') {
            std::borrow::Cow::Owned(event.replace("\r\n", "\n").replace('\r', "\n"))
        } else {
            std::borrow::Cow::Borrowed(event)
        };
        let mut data_lines: Vec<&str> = Vec::new();
        for line in normalized.lines() {
            if let Some(rest) = line.strip_prefix("data:") {
                let trimmed = rest.strip_prefix(' ').unwrap_or(rest).trim();
                data_lines.push(trimmed);
            }
        }
        if data_lines.is_empty() {
            return None;
        }
        Some(data_lines.join("\n"))
    }
}

impl Stream for SseStream {
    type Item = Result<String, LlmError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        // 熔断态：缓冲曾超限，直接终止流（fail-closed，不再消费底层字节）
        if self.overflowed {
            return Poll::Ready(None);
        }
        loop {
            // 1) 优先消费已缓冲的完整事件
            if let Some(event) = self.take_event() {
                match Self::extract_data(&event) {
                    Some(data) => return Poll::Ready(Some(Ok(data))),
                    None => continue, // 无 data 行（心跳/纯 event 行），跳过
                }
            }

            // 2) buffer 不完整时尝试 flush 末尾残留（流结束后）
            if self.done {
                if self.read_pos < self.buffer.len() {
                    let event = String::from_utf8_lossy(&self.buffer[self.read_pos..]).into_owned();
                    self.buffer.clear();
                    self.read_pos = 0;
                    self.scan_offset = 0;
                    return Poll::Ready(Self::extract_data(&event).map(Ok));
                }
                return Poll::Ready(None);
            }

            // 3) 拉取底层流：字节直接追加到 buffer，不在 chunk 边界解码 UTF-8
            match self.inner.as_mut().poll_next(cx) {
                Poll::Ready(Some(Ok(bytes))) => {
                    let unread_len = self.buffer.len().saturating_sub(self.read_pos);
                    if unread_len.saturating_add(bytes.len()) > MAX_BUFFER_BYTES {
                        // fail-closed：超限即释放缓冲并报错终止，不保留 16 MiB 内存直至 drop
                        self.overflowed = true;
                        self.buffer.clear();
                        self.read_pos = 0;
                        self.scan_offset = 0;
                        return Poll::Ready(Some(Err(LlmError::Parse(format!(
                            "SSE 事件缓冲超过 {MAX_BUFFER_BYTES} 字节仍无事件边界，判定为异常流并终止"
                        )))));
                    }
                    if self.read_pos > 0
                        && self.buffer.len().saturating_add(bytes.len()) > MAX_BUFFER_BYTES
                    {
                        let pos = self.read_pos;
                        self.buffer.drain(..pos);
                        self.scan_offset = self.scan_offset.saturating_sub(pos);
                        self.read_pos = 0;
                    }
                    self.buffer.extend_from_slice(&bytes);
                }
                Poll::Ready(Some(Err(e))) => {
                    return Poll::Ready(Some(Err(LlmError::Network(e.to_string()))));
                }
                Poll::Ready(None) => {
                    self.done = true;
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

/// 从 `reqwest::Response` 构造 `SseStream`（消费 response，返回 `'static` 流）。
///
/// 各 provider 调用此函数把 HTTP 响应体转为 SSE 事件流。
pub fn from_response(resp: reqwest::Response) -> SseStream {
    let byte_stream = resp.bytes_stream().map(|r| r.map(|b| b.to_vec())).boxed();
    SseStream::new(byte_stream)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::needless_pass_by_value)]

    use super::*;
    use futures::stream::{self, StreamExt};

    /// 构造合成字节流：把字符串切片逐个转为 `Ok(Vec<u8>)`，模拟 `reqwest` 的 `bytes_stream`。
    fn byte_stream(chunks: Vec<&str>) -> ByteStream {
        let items: Vec<Result<Vec<u8>, reqwest::Error>> = chunks
            .into_iter()
            .map(|s| Ok(s.as_bytes().to_vec()))
            .collect();
        stream::iter(items).boxed()
    }

    /// 收集 `SseStream` 所有 Ok 事件为字符串向量（遇 Err 则 panic，便于定位）。
    async fn collect_ok(mut sse: SseStream) -> Vec<String> {
        let mut out = Vec::new();
        while let Some(item) = sse.next().await {
            match item {
                Ok(s) => out.push(s),
                Err(e) => panic!("未预期的 SSE 错误: {e:?}"),
            }
        }
        out
    }

    #[tokio::test]
    async fn single_data_event_decoded() {
        // 单行 `data: {...}\n\n` → yield 一个 payload
        let sse = SseStream::new(byte_stream(vec!["data: {\"a\":1}\n\n"]));
        assert_eq!(collect_ok(sse).await, vec!["{\"a\":1}"]);
    }

    #[tokio::test]
    async fn multi_line_data_joined_with_newline() {
        // 多行 `data:` 拼接为 `\n` 分隔的单个 payload
        let sse = SseStream::new(byte_stream(vec!["data: line1\ndata: line2\n\n"]));
        assert_eq!(collect_ok(sse).await, vec!["line1\nline2"]);
    }

    #[tokio::test]
    async fn done_sentinel_yielded_as_data() {
        // SseStream 不解释 `[DONE]`，原样 yield（由消费方 chat_stream 判断流终止）
        let sse = SseStream::new(byte_stream(vec!["data: [DONE]\n\n"]));
        assert_eq!(collect_ok(sse).await, vec!["[DONE]"]);
    }

    #[tokio::test]
    async fn comment_and_event_only_lines_skipped() {
        // `:heartbeat` 心跳注释行与纯 `event:` 行无 `data:` 字段，被跳过
        let input = ":heartbeat\n\nevent: ping\ndata: hello\n\n";
        let sse = SseStream::new(byte_stream(vec![input]));
        assert_eq!(collect_ok(sse).await, vec!["hello"]);
    }

    #[tokio::test]
    async fn cross_chunk_event_assembled() {
        // 事件跨多个字节 chunk 边界，buffer 应正确拼接
        let sse = SseStream::new(byte_stream(vec!["data: {\"par", "t\":1}\n\n"]));
        assert_eq!(collect_ok(sse).await, vec!["{\"part\":1}"]);
    }

    #[tokio::test]
    async fn utf8_multibyte_cross_chunk_boundary() {
        // UTF-8 多字节字符跨 chunk 边界：不能在 chunk 边界用 from_utf8_lossy
        // "你好" 的 "你" = [E4 BD A0]，在第 7 字节切分（"你" 的首字节之后，非字符边界）
        let full = "data: 你好\n\n";
        let bytes = full.as_bytes();
        let mid = 7; // "data: "(6) + "你"首字节(1) = 7，非 char boundary
        let items: Vec<Result<Vec<u8>, reqwest::Error>> =
            vec![Ok(bytes[..mid].to_vec()), Ok(bytes[mid..].to_vec())];
        let sse = SseStream::new(stream::iter(items).boxed());
        assert_eq!(collect_ok(sse).await, vec!["你好"]);
    }

    #[tokio::test]
    async fn multiple_events_in_one_chunk() {
        // 单个 chunk 含多个事件，逐个 yield
        let sse = SseStream::new(byte_stream(vec!["data: one\n\ndata: two\n\n"]));
        assert_eq!(collect_ok(sse).await, vec!["one", "two"]);
    }

    #[tokio::test]
    async fn trailing_data_flushed_on_stream_end() {
        // 流结束时残留 buffer（无 `\n\n` 结尾）应被 flush 为最后一个事件
        let sse = SseStream::new(byte_stream(vec!["data: tail"]));
        assert_eq!(collect_ok(sse).await, vec!["tail"]);
    }

    #[tokio::test]
    async fn data_without_space_prefix() {
        // `data:` 后无空格也应解析（strip_prefix(' ') 失败时回退原值再 trim）
        let sse = SseStream::new(byte_stream(vec!["data:nospace\n\n"]));
        assert_eq!(collect_ok(sse).await, vec!["nospace"]);
    }

    #[tokio::test]
    async fn empty_stream_yields_nothing() {
        let sse = SseStream::new(byte_stream(vec![]));
        assert!(collect_ok(sse).await.is_empty(), "sse 应为空");
    }

    #[tokio::test]
    async fn crlf_event_delimiters_supported() {
        // `\r\n\r\n` 事件分隔符归一化
        let sse = SseStream::new(byte_stream(vec!["data: {\"a\":1}\r\n\r\n"]));
        assert_eq!(collect_ok(sse).await, vec!["{\"a\":1}"]);
    }

    #[tokio::test]
    async fn crlf_multi_events_in_one_chunk() {
        // CRLF 分隔的多个事件逐个 yield
        let sse = SseStream::new(byte_stream(vec!["data: one\r\n\r\ndata: two\r\n\r\n"]));
        assert_eq!(collect_ok(sse).await, vec!["one", "two"]);
    }

    #[tokio::test]
    async fn mixed_lf_crlf_delimiters() {
        // 混合 `\n\n` 与 `\r\n\r\n` 分隔符
        let sse = SseStream::new(byte_stream(vec!["data: one\n\ndata: two\r\n\r\n"]));
        assert_eq!(collect_ok(sse).await, vec!["one", "two"]);
    }

    #[tokio::test]
    async fn bare_cr_event_delimiter_supported() {
        // 裸 `\r\r` 分隔符（非标准但容错）
        let sse = SseStream::new(byte_stream(vec!["data: one\r\rdata: two\r\r"]));
        assert_eq!(collect_ok(sse).await, vec!["one", "two"]);
    }

    #[tokio::test]
    async fn crlf_within_event_lines_normalized() {
        // 事件内行尾 CRLF 归一化，payload 不带 `\r`
        let sse = SseStream::new(byte_stream(vec!["data: line1\r\ndata: line2\r\n\r\n"]));
        assert_eq!(collect_ok(sse).await, vec!["line1\nline2"]);
    }

    #[tokio::test]
    async fn crlf_split_across_chunks() {
        // `\r\n\r\n` 跨 chunk 边界（`\r` 与 `\n` 拆开）仍被识别
        let sse = SseStream::new(byte_stream(vec!["data: x\r", "\n\r", "\n"]));
        assert_eq!(collect_ok(sse).await, vec!["x"]);
    }

    #[test]
    fn extract_data_returns_none_for_no_data_lines() {
        // 纯 `event:` / `:comment` 行无 data，extract_data 返回 None
        assert!(SseStream::extract_data("event: ping\n\n").is_none());
        assert!(SseStream::extract_data(":comment\n\n").is_none());
    }

    #[test]
    fn extract_data_trims_payload() {
        // data 后的前导/尾随空白被 trim
        assert_eq!(
            SseStream::extract_data("data:   hi   \n\n"),
            Some("hi".to_string())
        );
    }

    #[test]
    fn extract_data_joins_multi_line() {
        let event = "data: a\ndata: b\ndata: c\n\n";
        assert_eq!(SseStream::extract_data(event), Some("a\nb\nc".to_string()));
    }

    #[tokio::test]
    async fn oversized_buffer_without_boundary_fails_closed() {
        // 无事件边界的超限字节流 → Parse 错误且流终止
        // （fail-closed），后续 poll 不再产出任何项。
        let chunk = vec![b'a'; 1024 * 1024]; // 1 MiB × 17 > 16 MiB 上限
        let items: Vec<Result<Vec<u8>, reqwest::Error>> =
            (0..17).map(|_| Ok(chunk.clone())).collect();
        let mut sse = SseStream::new(stream::iter(items).boxed());

        // 首个产出即应为 Parse 错误（超限前不会有任何事件被解析）
        match sse.next().await {
            Some(Err(LlmError::Parse(_))) => {}
            other => panic!("期望首个产出为 Parse 错误，得到 {other:?}"),
        }
        // 熔断标记置位后流应终止（不继续消费底层字节）
        assert!(sse.next().await.is_none(), "熔断后流应终止");
    }
}
