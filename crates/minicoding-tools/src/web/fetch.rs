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
    let valid_len = minicoding_core::util::trim_incomplete_utf8_tail_len(&body, capped);
    Ok((
        String::from_utf8_lossy(&body[..valid_len]).into_owned(),
        capped,
    ))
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
#[path = "fetch_tests.rs"]
mod tests;
