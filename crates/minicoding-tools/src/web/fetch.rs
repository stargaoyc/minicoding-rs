//! `web.fetch`：获取 URL 内容，HTML→Markdown。
//!
//! SSRF 防护（[`super::ssrf::validate_url`]）→ reqwest GET → `htmd` 转 Markdown。
//! `SideEffect::Network`（需经权限审批）。输出截断到 `ctx.max_output_bytes`。

use minicoding_core::model::{SideEffect, ToolError, ToolResult, ToolSchema};
use minicoding_core::provider::BoxFuture;
use minicoding_core::tool::{RenderIntent, Tool};
use std::net::{IpAddr, SocketAddr};

/// `web.fetch` 工具。
pub struct WebFetch {
    schema: ToolSchema,
}

impl WebFetch {
    #[must_use]
    pub fn new() -> Self {
        let schema = ToolSchema {
            name: "web.fetch".into(),
            description: "获取 URL 内容并转为 Markdown。SSRF 防护：拒绝私有/loopback IP。".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "url": {
                        "type": "string",
                        "description": "要获取的 http/https URL"
                    }
                },
                "required": ["url"]
            }),
        };
        Self { schema }
    }
}

impl Default for WebFetch {
    fn default() -> Self {
        Self::new()
    }
}

impl Tool for WebFetch {
    fn name(&self) -> &str {
        &self.schema.name
    }
    fn schema(&self) -> &ToolSchema {
        &self.schema
    }
    fn side_effect(&self) -> SideEffect {
        SideEffect::Network
    }

    fn execute(
        &self,
        params: serde_json::Value,
        ctx: &minicoding_core::tool::ToolContext,
    ) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
        let max_bytes = ctx.max_output_bytes;
        let timeout = ctx.timeout;
        let canceller = ctx.canceller.clone();
        Box::pin(async move {
            let url: String = params
                .get("url")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ToolError::InvalidInput("url 缺失".into()))?
                .to_string();

            // Full fetch pipeline (per-hop SSRF validation + IP pinning + redirects + body read)
            // runs inside `ctx.timeout` and responds immediately to `ctx.canceller`.
            tokio::select! {
                () = canceller.cancelled() => Err(ToolError::Cancelled),
                res = tokio::time::timeout(timeout, fetch_and_convert_with_ssrf(&url, max_bytes, true)) => {
                    match res {
                        Ok(result) => result,
                        Err(elapsed) => Ok(ToolResult::err_text(format!(
                            "web.fetch 执行超时（超过 {elapsed:?}）"
                        ))),
                    }
                }
            }
        })
    }

    /// 渲染意图：抓取内容（Markdown 文本）默认文本直出。
    fn render_output(&self, result: &ToolResult) -> RenderIntent {
        RenderIntent::default_for(result)
    }
}

/// Minimum HTTP response body read cap (256 KiB) so HTML conversion can parse full pages
/// even when `ctx.max_output_bytes` is small.
const MIN_BODY_CAP_BYTES: usize = 256 * 1024;

/// Stream response body up to `max_bytes`, returning `(body, was_capped)`.
pub(crate) async fn read_body_capped_with_limit(
    resp: reqwest::Response,
    max_bytes: usize,
) -> Result<(String, bool), ToolError> {
    use futures::StreamExt;
    let mut stream = resp.bytes_stream();
    let mut body: Vec<u8> = Vec::new();
    let mut capped = false;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| ToolError::Exec(format!("读取响应体失败: {e}")))?;
        let remain = max_bytes.saturating_sub(body.len());
        if remain == 0 {
            capped = true;
            break;
        }
        // 只追加到上限为止（半截 chunk 也截断），随后停止读取
        let take = remain.min(chunk.len());
        body.extend_from_slice(&chunk[..take]);
        if take < chunk.len() {
            capped = true;
            break;
        }
    }
    Ok((String::from_utf8_lossy(&body).into_owned(), capped))
}

/// Execute HTTP GET with manual per-hop redirect following, HTML-to-Markdown conversion,
/// and bounded output truncation.
///
/// When `enforce_ssrf` is `true` (all production calls), every hop validates the URL and
/// pins the resolved IP via `Client::resolve()` to close DNS rebinding TOCTOU windows.
async fn fetch_and_convert_with_ssrf(
    url: &str,
    max_bytes: usize,
    enforce_ssrf: bool,
) -> Result<ToolResult, ToolError> {
    const MAX_REDIRECTS: usize = 5;
    let mut hops = 0usize;

    let mut current = url.to_string();
    let resp = loop {
        let pinned_ip = if enforce_ssrf {
            let validated_ips = super::ssrf::validate_url_resolved(&current).await?;
            let (host, port) = host_port_of(&current)?;
            Some((pin_decision(&host, &validated_ips)?, port, host))
        } else {
            None
        };
        let mut builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
        if let Some((ip, port, ref host)) = pinned_ip
            && host.parse::<IpAddr>().is_err()
        {
            tracing::debug!(host = %host, pinned = %ip, "web.fetch 连接目标已钉住");
            builder = builder.resolve(host, SocketAddr::new(ip, port));
        }
        let client = builder
            .build()
            .map_err(|e| ToolError::Exec(format!("HTTP client 构建失败: {e}")))?;

        let resp = client
            .get(&current)
            .header(
                "User-Agent",
                concat!("minicoding/", env!("CARGO_PKG_VERSION")),
            )
            .send()
            .await
            .map_err(|e| ToolError::Exec(format!("HTTP 请求失败: {e}")))?;
        if resp.status().is_redirection() {
            hops += 1;
            if hops > MAX_REDIRECTS {
                return Err(ToolError::Exec(format!(
                    "重定向超过 {MAX_REDIRECTS} 跳上限"
                )));
            }
            let Some(next) = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
            else {
                return Err(ToolError::Exec("重定向缺少 Location 头".into()));
            };
            current = join_redirect_url(&current, next)?;
            if current.len() > 2048 {
                return Err(ToolError::Exec("重定向 URL 过长".into()));
            }
            continue;
        }
        break resp;
    };

    if !resp.status().is_success() {
        return Err(ToolError::Exec(format!("HTTP {}", resp.status())));
    }

    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    let (body, body_capped) =
        read_body_capped_with_limit(resp, max_bytes.max(MIN_BODY_CAP_BYTES)).await?;

    let ct_lower = content_type.to_ascii_lowercase();
    let is_html = ct_lower.contains("text/html") || ct_lower.contains("application/xhtml+xml");
    let markdown = if is_html {
        // 大页面 HTML→Markdown 解析属 CPU 密集任务，移出 async worker 防阻塞事件循环（零额外整页克隆）。
        if body.len() > 64 * 1024 {
            tokio::task::spawn_blocking(move || match htmd::convert(&body) {
                Ok(md) => md,
                Err(e) => {
                    tracing::warn!(error = %e, "htmd convert failed, returning raw body");
                    body
                }
            })
            .await
            .unwrap_or_default()
        } else {
            match htmd::convert(&body) {
                Ok(md) => md,
                Err(e) => {
                    tracing::warn!(error = %e, "htmd convert failed, returning raw body");
                    body
                }
            }
        }
    } else {
        body
    };

    let (truncated, was_truncated) = crate::util::truncate_output(markdown, max_bytes);

    let mut result = ToolResult::ok_text(truncated);
    result.metadata.truncated = was_truncated || body_capped;
    Ok(result)
}

#[cfg(test)]
async fn fetch_and_convert(url: &str, max_bytes: usize) -> Result<ToolResult, ToolError> {
    fetch_and_convert_with_ssrf(url, max_bytes, false).await
}

/// Extract `(host, port)` with IPv6 brackets stripped so literal IP parsing works uniformly.
pub(crate) fn host_port_of(url_str: &str) -> Result<(String, u16), ToolError> {
    let parsed = url::Url::parse(url_str)
        .map_err(|e| ToolError::InvalidInput(format!("URL 解析失败: {e}")))?;
    let host = match parsed.host() {
        Some(url::Host::Ipv4(v4)) => v4.to_string(),
        Some(url::Host::Ipv6(v6)) => v6.to_string(),
        Some(url::Host::Domain(domain)) => domain.to_string(),
        None => return Err(ToolError::InvalidInput("URL 缺少 hostname".into())),
    };
    Ok((host, parsed.port_or_known_default().unwrap_or(80)))
}

/// DNS 解析-连接 IP pinning 决策（纯函数，便于单测）。
///
/// - host 为 IP 字面量：直接返回该 IP（上游 [`super::ssrf::validate_ip`] 已
///   确认合规，字面量无解析环节、无 rebinding 窗口）；
/// - 域名：对解析出的**全部**候选 IP 逐一过 SSRF 校验——任一违规即拒绝整次
///   请求（fail-closed，防多记录部分投毒）；全部合规取第一个作钉住目标。
///
/// 调用方把返回的 IP 经 `Client::resolve()` 钉住，保证实际连接的就是校验时
/// 见过的那次解析结果。
pub(crate) fn pin_decision(host: &str, resolved_ips: &[IpAddr]) -> Result<IpAddr, ToolError> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(ip);
    }
    for ip in resolved_ips {
        super::ssrf::validate_ip(ip)?;
    }
    resolved_ips
        .first()
        .copied()
        .ok_or_else(|| ToolError::Exec(format!("无可钉住的解析地址 `{host}`（fail-closed）")))
}

/// 解析相对 Location 为绝对 URL（同 scheme/host，路径合并）。
///
/// 相对 Location 按 **RFC 3986 路径合并**解析
/// ——此前一律拼到 origin 根，`https://a.com/b/c` 上的 `Location: d/e` 会错误
/// 跳到 `https://a.com/d/e`（应为 `/b/d/e`）。以 `..`/`.` 开头的段同样按
/// 规则消解；`//host/path` 形态按协议相对处理保留 authority。
///
/// scheme 判定大小写不敏感（RFC 7230 scheme
/// 为大小写不敏感 token）——`Location: HTTPS://a.com/x` 此前被误判为相对
/// 路径拼到 origin 前缀后产出畸形 URL 且直连失败。
///
/// `pub(crate)`：`web.search` 逐跳跟随重定向复用。
pub(crate) fn join_redirect_url(base: &str, location: &str) -> Result<String, ToolError> {
    if location
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
        || location
            .get(..8)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
    {
        return Ok(location.to_string());
    }
    // 相对路径：取 base 的 scheme+authority 前缀拼接
    let Some(scheme_end) = base.find("://") else {
        return Err(ToolError::Exec("无效的 base URL".into()));
    };
    let rest = &base[scheme_end + 3..];
    let authority_len = rest.find('/').unwrap_or(rest.len());
    let origin = &base[..scheme_end + 3 + authority_len];
    let base_path = rest.get(authority_len..).unwrap_or("");

    if location.starts_with("//") {
        // 协议相对：`//host/path` → scheme + location
        let scheme_only = &base[..=scheme_end];
        return Ok(format!("{scheme_only}{location}"));
    }
    if location.starts_with('/') {
        return Ok(format!("{origin}{location}"));
    }

    // 相对路径：基于当前路径的"目录"部分合并（去掉最后一段与 query）
    let dir = match base_path.rfind('/') {
        Some(idx) => &base_path[..=idx],
        None => "/",
    };
    let mut segments: Vec<&str> = dir
        .trim_start_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    let mut trailing_slash = false;
    for seg in location.split('/') {
        match seg {
            "" => trailing_slash = true,
            "." => {}
            ".." => {
                segments.pop();
                trailing_slash = false;
            }
            s => {
                segments.push(s);
                trailing_slash = false;
            }
        }
    }
    if trailing_slash {
        let mut path = segments.join("/");
        path.push('/');
        return Ok(format!("{origin}/{path}"));
    }
    Ok(format!("{origin}/{}", segments.join("/")))
}

#[cfg(test)]
mod redirect_tests {
    use super::join_redirect_url;

    #[test]
    fn absolute_location_passthrough() {
        assert_eq!(
            join_redirect_url("https://a.com/x", "https://b.com/y").expect("abs"),
            "https://b.com/y"
        );
    }

    #[test]
    fn relative_location_joined_to_origin() {
        assert_eq!(
            join_redirect_url("https://a.com/x/y", "/z").expect("rel"),
            "https://a.com/z"
        );
    }

    #[test]
    fn relative_location_resolves_against_current_directory() {
        // 相对 Location 基于当前路径目录合并（RFC 3986）
        assert_eq!(
            join_redirect_url("https://a.com/b/c", "d/e").expect("rel"),
            "https://a.com/b/d/e"
        );
        assert_eq!(
            join_redirect_url("https://a.com/b/c", "../d").expect("up"),
            "https://a.com/d"
        );
        assert_eq!(
            join_redirect_url("https://a.com/b", "./c/").expect("dot"),
            "https://a.com/c/"
        );
    }

    #[test]
    fn invalid_base_rejected() {
        assert!(join_redirect_url("not-a-url", "/z").is_err());
    }

    #[test]
    fn uppercase_scheme_location_treated_as_absolute() {
        // RFC 7230 scheme 大小写不敏感——
        // `HTTPS://`/`HTTP://` 此前被误判为相对路径拼到 origin 前缀。
        assert_eq!(
            join_redirect_url("https://a.com/x", "HTTPS://b.com/y").expect("upper https"),
            "HTTPS://b.com/y"
        );
        assert_eq!(
            join_redirect_url("http://a.com/x", "HTTP://b.com/y").expect("upper http"),
            "HTTP://b.com/y"
        );
        assert_eq!(
            join_redirect_url("https://a.com/x", "HtTpS://b.com/y").expect("mixed case"),
            "HtTpS://b.com/y"
        );
    }
}

#[cfg(test)]
mod pin_tests {
    #![allow(clippy::pedantic)]
    use super::{IpAddr, host_port_of, pin_decision};

    fn ips(list: &[&str]) -> Vec<IpAddr> {
        list.iter().map(|s| s.parse().expect("test ip")).collect()
    }

    #[test]
    fn ip_literal_passes_through_without_resolution() {
        // IP 字面量直通：无解析环节，直接作为钉住目标
        let ip = pin_decision("93.184.216.34", &[]).expect("literal");
        assert_eq!(ip, "93.184.216.34".parse::<IpAddr>().unwrap());
        let v6 = pin_decision("2606:4700::1111", &[]).expect("v6 literal");
        assert_eq!(v6.to_string(), "2606:4700::1111");
    }

    #[test]
    fn all_valid_ips_pinned_to_first() {
        // 多 IP 全合规：取第一个作钉住目标
        let candidates = ips(&["8.8.8.8", "1.1.1.1", "9.9.9.9"]);
        let pinned = pin_decision("dns.example.com", &candidates).expect("pin");
        assert_eq!(pinned, "8.8.8.8".parse::<IpAddr>().unwrap());
    }

    #[test]
    fn any_blocked_ip_fails_closed() {
        // 任一候选违规即拒绝整次请求（fail-closed，防多记录部分投毒）
        let candidates = ips(&["8.8.8.8", "10.0.0.1"]);
        assert!(pin_decision("mixed.example.com", &candidates).is_err());

        // IPv4-mapped IPv6 云元数据地址同样触发 fail-closed
        let mapped = ips(&["::ffff:169.254.169.254"]);
        assert!(pin_decision("rebind.example.com", &mapped).is_err());
    }

    #[test]
    fn empty_resolution_fails_closed() {
        assert!(pin_decision("no-record.example.com", &[]).is_err());
    }

    #[test]
    fn host_port_extracts_defaults() {
        let (host, port) = host_port_of("https://example.com/x").expect("https");
        assert_eq!((host.as_str(), port), ("example.com", 443));
        let (host, port) = host_port_of("http://example.com:8080/x").expect("http port");
        assert_eq!((host.as_str(), port), ("example.com", 8080));
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use minicoding_core::model::ToolContent;
    use minicoding_core::tool::ToolContext;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn make_ctx() -> ToolContext {
        ToolContext::new("/tmp/proj".into(), "test".to_string())
    }

    /// 提取 `ToolResult` 文本内容（测试辅助）。
    fn result_text(result: &ToolResult) -> &str {
        match &result.content {
            ToolContent::Text(t) => t,
            _ => "",
        }
    }

    // ---- WebFetch::execute 路径（SSRF / 输入校验）----

    #[tokio::test]
    async fn execute_missing_url_returns_invalid_input() {
        let tool = WebFetch::new();
        let result = tool.execute(serde_json::json!({}), &make_ctx()).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput(_)));
    }

    #[tokio::test]
    async fn execute_url_not_string_returns_invalid_input() {
        let tool = WebFetch::new();
        let result = tool
            .execute(serde_json::json!({"url": 123}), &make_ctx())
            .await;
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), ToolError::InvalidInput(_)));
    }

    #[tokio::test]
    async fn execute_ssrf_rejects_private_ip() {
        let tool = WebFetch::new();
        let result = tool
            .execute(serde_json::json!({"url": "http://127.0.0.1/"}), &make_ctx())
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn execute_ssrf_rejects_non_http_scheme() {
        let tool = WebFetch::new();
        let result = tool
            .execute(
                serde_json::json!({"url": "ftp://example.com/"}),
                &make_ctx(),
            )
            .await;
        assert!(result.is_err());
    }

    #[test]
    fn execute_side_effect_is_network() {
        let tool = WebFetch::new();
        assert_eq!(tool.side_effect(), SideEffect::Network);
    }

    #[test]
    fn execute_schema_has_correct_name() {
        let tool = WebFetch::new();
        assert_eq!(tool.name(), "web.fetch");
    }

    #[test]
    fn execute_default_equals_new() {
        let a = WebFetch::new();
        let b = WebFetch::default();
        assert_eq!(a.name(), b.name());
        assert_eq!(a.schema().name, b.schema().name);
    }

    // ---- fetch_and_convert：content-type 与 HTML→Markdown ----
    // 直接调用 `fetch_and_convert` 绕过 SSRF（mock server 用 127.0.0.1）。
    // 用 `set_body_raw` 指定 content-type（`set_body_string` 会强制 text/plain）。

    #[tokio::test]
    async fn html_content_converts_to_markdown() {
        let server = MockServer::start().await;
        let html = "<html><head><title>T</title></head>\
                    <body><h1>Hello</h1><p>World</p></body></html>";
        Mock::given(method("GET"))
            .and(path("/page"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(html.as_bytes().to_owned(), "text/html; charset=utf-8"),
            )
            .mount(&server)
            .await;

        let url = format!("{}/page", server.uri());
        let result = fetch_and_convert(&url, 1024 * 1024)
            .await
            .expect("fetch should succeed");
        assert!(!result.is_error);
        let text = result_text(&result);
        // HTML→Markdown 后应包含标题与段落文本，且转为 Markdown（# Hello）
        assert!(text.contains("Hello"));
        assert!(text.contains("World"));
        assert!(!text.contains("<h1>"));
        assert!(!text.contains("<p>"));
    }

    #[tokio::test]
    async fn plain_text_returned_as_is() {
        let server = MockServer::start().await;
        let body = "just plain text\nline two";
        Mock::given(method("GET"))
            .and(path("/raw"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_owned(), "text/plain"),
            )
            .mount(&server)
            .await;

        let url = format!("{}/raw", server.uri());
        let result = fetch_and_convert(&url, 1024 * 1024)
            .await
            .expect("fetch should succeed");
        let text = result_text(&result);
        assert_eq!(text, body);
    }

    #[tokio::test]
    async fn json_content_returned_as_is() {
        let server = MockServer::start().await;
        let body = r#"{"key":"value","n":42}"#;
        Mock::given(method("GET"))
            .and(path("/api"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(body.as_bytes().to_owned(), "application/json"),
            )
            .mount(&server)
            .await;

        let url = format!("{}/api", server.uri());
        let result = fetch_and_convert(&url, 1024 * 1024)
            .await
            .expect("fetch should succeed");
        let text = result_text(&result);
        assert!(text.contains(r#""key":"value""#));
        assert!(text.contains("42"));
    }

    #[tokio::test]
    async fn missing_content_type_returns_body_as_text() {
        let server = MockServer::start().await;
        let body = "no content type header";
        // set_body_raw with empty mime → wiremock 不设置 content-type header
        Mock::given(method("GET"))
            .and(path("/no-ct"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_owned(), ""))
            .mount(&server)
            .await;

        let url = format!("{}/no-ct", server.uri());
        let result = fetch_and_convert(&url, 1024 * 1024)
            .await
            .expect("fetch should succeed");
        let text = result_text(&result);
        assert_eq!(text, body);
    }

    #[tokio::test]
    async fn non_success_status_returns_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/notfound"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;

        let url = format!("{}/notfound", server.uri());
        let result = fetch_and_convert(&url, 1024 * 1024).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        match err {
            ToolError::Exec(msg) => assert!(msg.contains("404")),
            other => panic!("expected Exec error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn server_error_returns_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/err"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let url = format!("{}/err", server.uri());
        let result = fetch_and_convert(&url, 1024 * 1024).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn large_body_truncated_to_max_bytes() {
        let server = MockServer::start().await;
        // 4KB body，远超 1KB 上限
        let body = "A".repeat(4 * 1024);
        Mock::given(method("GET"))
            .and(path("/big"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_owned(), "text/plain"),
            )
            .mount(&server)
            .await;

        let url = format!("{}/big", server.uri());
        let result = fetch_and_convert(&url, 1024)
            .await
            .expect("fetch should succeed");
        let text = result_text(&result);
        assert!(
            text.len() <= 1024,
            "截断后不应超过 max_bytes: {}",
            text.len()
        );
        assert!(text.starts_with('A'));
        assert!(text.ends_with("\n...[output truncated]"));
    }

    #[tokio::test]
    async fn oversized_body_capped_at_limit_with_metadata() {
        // + ：响应体超过
        // body 上限（= max_output_bytes 派生的 `max_bytes.max(MIN_BODY_CAP)`）
        // → 停止读取、metadata.truncated 标注。上限跟随 max_bytes（不再硬编码
        // 10MiB），此处用小 max_bytes 隔离触发 body 级截断。
        let server = MockServer::start().await;
        let body = "B".repeat(2 * 1024 * 1024); // 2MiB > 256KiB 下限
        Mock::given(method("GET"))
            .and(path("/huge"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_owned(), "text/plain"),
            )
            .mount(&server)
            .await;

        let url = format!("{}/huge", server.uri());
        // 输出预算 1MiB：body 上限 = max(1MiB, 256KiB) = 1MiB < 2MiB，
        // 触发 body 级截断（text/plain 不经转换，body 即输出，且输出预算与
        // body 上限对齐，隔离变量）
        let result = fetch_and_convert(&url, 1024 * 1024)
            .await
            .expect("fetch should succeed");
        assert!(result.metadata.truncated, "超限应标注 truncated");
        match &result.content {
            ToolContent::Text(t) => {
                assert!(
                    t.len() <= 1024 * 1024 + 1024,
                    "响应体应被限制在 body 上限内: {}",
                    t.len()
                );
                assert!(t.starts_with('B'));
            }
            other => panic!("expected text content, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn small_body_not_marked_truncated() {
        //  回归补充：未触上限的正常响应不误标 truncated。
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/small"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(b"tiny".to_vec(), "text/plain"))
            .mount(&server)
            .await;
        let url = format!("{}/small", server.uri());
        let result = fetch_and_convert(&url, 1024 * 1024)
            .await
            .expect("fetch should succeed");
        assert!(!result.metadata.truncated);
    }

    #[tokio::test]
    async fn sends_user_agent_header() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/ua"))
            .and(header(
                "User-Agent",
                concat!("minicoding/", env!("CARGO_PKG_VERSION")),
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw("ok".as_bytes().to_owned(), "text/plain"),
            )
            .mount(&server)
            .await;

        let url = format!("{}/ua", server.uri());
        let result = fetch_and_convert(&url, 1024 * 1024)
            .await
            .expect("fetch should succeed (UA matched)");
        assert!(!result.is_error);
    }

    #[tokio::test]
    async fn follows_redirects_up_to_limit() {
        let server = MockServer::start().await;
        // /redir → 302 → /target
        Mock::given(method("GET"))
            .and(path("/redir"))
            .respond_with(ResponseTemplate::new(302).insert_header("Location", "/target"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/target"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw("redirected content".as_bytes().to_owned(), "text/plain"),
            )
            .mount(&server)
            .await;

        let url = format!("{}/redir", server.uri());
        let result = fetch_and_convert(&url, 1024 * 1024)
            .await
            .expect("fetch should follow redirect");
        let text = result_text(&result);
        assert_eq!(text, "redirected content");
    }

    #[tokio::test]
    async fn empty_body_returns_empty_text() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/empty"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw("".as_bytes().to_owned(), "text/plain"),
            )
            .mount(&server)
            .await;

        let url = format!("{}/empty", server.uri());
        let result = fetch_and_convert(&url, 1024 * 1024)
            .await
            .expect("fetch should succeed");
        assert_eq!(result_text(&result), "");
        assert!(!result.is_error);
    }

    #[tokio::test]
    async fn html_with_complex_structure_converts() {
        let server = MockServer::start().await;
        // 包含列表、链接、代码块
        let html = "<html><body>\
                    <h2>Title</h2>\
                    <ul><li>Item 1</li><li>Item 2</li></ul>\
                    <a href=\"https://example.com\">link</a>\
                    <pre><code>let x = 1;</code></pre>\
                    </body></html>";
        Mock::given(method("GET"))
            .and(path("/complex"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(html.as_bytes().to_owned(), "text/html"),
            )
            .mount(&server)
            .await;

        let url = format!("{}/complex", server.uri());
        let result = fetch_and_convert(&url, 1024 * 1024)
            .await
            .expect("fetch should succeed");
        let text = result_text(&result);
        // 转换后应包含文本内容
        assert!(text.contains("Title"));
        assert!(text.contains("Item 1"));
        assert!(text.contains("Item 2"));
        assert!(text.contains("link"));
        assert!(text.contains("let x = 1;"));
    }

    #[tokio::test]
    async fn xhtml_content_type_converts_to_markdown() {
        let server = MockServer::start().await;
        let html = "<html><body><h1>XHTML</h1></body></html>";
        Mock::given(method("GET"))
            .and(path("/xhtml"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(html.as_bytes().to_owned(), "application/xhtml+xml"),
            )
            .mount(&server)
            .await;

        let url = format!("{}/xhtml", server.uri());
        let result = fetch_and_convert(&url, 1024 * 1024)
            .await
            .expect("fetch should succeed");
        let text = result_text(&result);
        // application/xhtml+xml 应作为 HTML 转换为 Markdown
        assert!(text.contains("XHTML"));
        assert!(!text.contains("<h1>"));
    }

    #[tokio::test]
    async fn xml_content_type_not_treated_as_html() {
        let server = MockServer::start().await;
        let xml = "<root><item>XML</item></root>";
        Mock::given(method("GET"))
            .and(path("/xml"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(xml.as_bytes().to_owned(), "application/xml"),
            )
            .mount(&server)
            .await;

        let url = format!("{}/xml", server.uri());
        let result = fetch_and_convert(&url, 1024 * 1024)
            .await
            .expect("fetch should succeed");
        let text = result_text(&result);
        // 非 HTML/XHTML 的 application/xml 按原文返回
        assert!(text.contains("<item>XML</item>"));
    }

    #[tokio::test]
    async fn html_with_charset_in_content_type_converts() {
        let server = MockServer::start().await;
        let html = "<html><body><h1>Test</h1></body></html>";
        Mock::given(method("GET"))
            .and(path("/charset"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(html.as_bytes().to_owned(), "text/html; charset=iso-8859-1"),
            )
            .mount(&server)
            .await;

        let url = format!("{}/charset", server.uri());
        let result = fetch_and_convert(&url, 1024 * 1024)
            .await
            .expect("fetch should succeed");
        let text = result_text(&result);
        // content-type 含 "text/html" 子串（即使带 charset），应触发转换
        assert!(text.contains("Test"));
        assert!(!text.contains("<h1>"));
    }
}
