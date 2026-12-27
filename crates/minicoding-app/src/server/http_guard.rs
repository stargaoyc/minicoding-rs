//! HTTP 鉴权与 `Host` 头防 DNS Rebinding 中间件（自 `http.rs` 拆分）。

use super::AppState;
use axum::Router;
use axum::response::IntoResponse;

/// 为 API 路由挂载可选 Bearer/SSE 鉴权中间件（`auth_token == None` 时直通）。
pub(super) fn apply_auth_guard(
    routes: Router<AppState>,
    auth_token: Option<&str>,
) -> Router<AppState> {
    let Some(token) = auth_token else {
        return routes;
    };
    let expected = token.to_string();
    routes.layer(axum::middleware::from_fn(
        move |req: axum::extract::Request, next: axum::middleware::Next| {
            let expected = expected.clone();
            async move {
                let path = req.uri().path();
                let authorized = path == "/health"
                    || req.method() == axum::http::Method::OPTIONS
                    || request_authorized(&req, &expected);
                if !authorized {
                    return (
                        axum::http::StatusCode::UNAUTHORIZED,
                        axum::Json(serde_json::json!({
                            "error": "unauthorized",
                            "hint": "请配置访问令牌：Web 模式在设置中填入 SERVER_TOKEN（服务端启动时打印），或使用 --no-auth 仅限本机",
                        })),
                    )
                        .into_response();
                }
                next.run(req).await
            }
        },
    ))
}

/// 为 API 路由挂载 HTTP `Host` 头守卫中间件（防 DNS Rebinding / CVE-2026-82533）。
pub(super) fn apply_host_guard(
    routes: Router<AppState>,
    cors_origins: &[String],
) -> Router<AppState> {
    let allowed_hosts = extract_allowed_hosts(cors_origins);
    routes.layer(axum::middleware::from_fn(
        move |req: axum::extract::Request, next: axum::middleware::Next| {
            let allowed_hosts = allowed_hosts.clone();
            async move {
                if let Some(host_val) = req.headers().get(axum::http::header::HOST) {
                    let Ok(host_str) = host_val.to_str() else {
                        return (
                            axum::http::StatusCode::FORBIDDEN,
                            axum::Json(serde_json::json!({
                                "error": "invalid_host",
                                "hint": "拒绝非 UTF-8 Host 头（防 DNS Rebinding）",
                            })),
                        )
                            .into_response();
                    };
                    if !is_allowed_host_header(host_str, &allowed_hosts) {
                        tracing::warn!(host = %host_str, "blocked request with untrusted Host header (DNS rebinding guard)");
                        return (
                            axum::http::StatusCode::FORBIDDEN,
                            axum::Json(serde_json::json!({
                                "error": "forbidden_host",
                                "hint": "拒绝非本机 Host 头（防 DNS Rebinding / CVE-2026-82533）；如需远程访问请显式配置 --cors-origin",
                            })),
                        )
                            .into_response();
                    }
                }
                next.run(req).await
            }
        },
    ))
}

/// 从显式 `--cors-origin` 列表中提取额外放行的 Host 名（小写，不含端口）。
pub(super) fn extract_allowed_hosts(cors_origins: &[String]) -> Vec<String> {
    cors_origins
        .iter()
        .filter_map(|origin| {
            let rest = origin
                .strip_prefix("http://")
                .or_else(|| origin.strip_prefix("https://"))?;
            let authority = rest.split('/').next()?;
            parse_host_header(authority).map(str::to_ascii_lowercase)
        })
        .collect()
}

/// 严格解析 HTTP `Host` / authority 头部并剥离合法端口（fail-closed 拒绝 `localhost:8080@evil.com`、`[::1]evil`、非法端口与控制字符）。
pub(super) fn parse_host_header(host: &str) -> Option<&str> {
    let trimmed = host.trim();
    if trimmed.is_empty()
        || trimmed
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control() || matches!(b, b'@' | b'/'))
    {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let end = rest.find(']')?;
        let addr = &rest[..end];
        if addr.is_empty() {
            return None;
        }
        let tail = &rest[end + 1..];
        if tail.is_empty() {
            return Some(addr);
        }
        let port_str = tail.strip_prefix(':')?;
        let port: u16 = port_str.parse().ok()?;
        return (port > 0).then_some(addr);
    }
    if let Some((name, port_str)) = trimmed.split_once(':') {
        if name.is_empty() || port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let port: u16 = port_str.parse().ok()?;
        return (port > 0).then_some(name);
    }
    Some(trimmed)
}

/// 校验 HTTP `Host` 头（防 DNS Rebinding / Host Header Spoofing）：
/// 默认仅允许本机环回主机名（`localhost` / `127.0.0.1` / `::1`）或显式 `--cors-origin` 声明的主机。
pub(super) fn is_allowed_host_header(host: &str, extra_allowed: &[String]) -> bool {
    let Some(bare) = parse_host_header(host) else {
        return false;
    };
    let bare = bare.to_ascii_lowercase();
    if matches!(bare.as_str(), "localhost" | "127.0.0.1" | "::1") {
        return true;
    }
    extra_allowed.iter().any(|allowed| allowed == &bare)
}

/// 校验 IPv4 地址是否命中云元数据 / 链路本地 / 未指定 / 多播禁区（放行本机开发回环与私网网关）。
fn is_blocked_api_base_ipv4(v4: std::net::Ipv4Addr) -> bool {
    v4.is_link_local() || v4.is_unspecified() || v4.is_multicast() || v4.octets()[0] == 0
}

/// 校验 IPv6 地址（含 IPv4-mapped / IPv4-compatible / NAT64 / 6to4 / Teredo 隧道）是否命中 SSRF 禁区。
fn is_blocked_api_base_ipv6(v6: std::net::Ipv6Addr) -> bool {
    if let Some(v4) = v6.to_ipv4_mapped() {
        return is_blocked_api_base_ipv4(v4);
    }
    let segs = v6.segments();
    if segs[0..6] == [0, 0, 0, 0, 0, 0] && !(segs[6] == 0 && segs[7] <= 1) {
        let v4 = std::net::Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xff) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xff) as u8,
        );
        return is_blocked_api_base_ipv4(v4);
    }
    if segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2..6] == [0, 0, 0, 0] {
        let v4 = std::net::Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xff) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xff) as u8,
        );
        return is_blocked_api_base_ipv4(v4);
    }
    if segs[0] == 0x2002 {
        let v4 = std::net::Ipv4Addr::new(
            (segs[1] >> 8) as u8,
            (segs[1] & 0xff) as u8,
            (segs[2] >> 8) as u8,
            (segs[2] & 0xff) as u8,
        );
        return is_blocked_api_base_ipv4(v4);
    }
    if segs[0] == 0x2001 && segs[1] == 0x0000 {
        let hi = !segs[6];
        let lo = !segs[7];
        let v4 = std::net::Ipv4Addr::new(
            (hi >> 8) as u8,
            (hi & 0xff) as u8,
            (lo >> 8) as u8,
            (lo & 0xff) as u8,
        );
        return is_blocked_api_base_ipv4(v4);
    }
    let is_aws_imds_v6 = segs == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254];
    v6.is_unspecified() || v6.is_multicast() || (segs[0] & 0xffc0) == 0xfe80 || is_aws_imds_v6
}

/// 校验 `POST /sessions` 传入的自定义 `api_base`（防 SSRF 与云元数据/非 HTTP 协议注入）。
///
/// 放行 `http://` 与 `https://`（含本机 Ollama/vLLM 环回与私网代理），拦截非 HTTP scheme、
/// 缺失 host、云元数据域名、链路本地/未指定/多播 IP 及 IPv6 隧道封装变体。
pub(super) fn validate_session_api_base(raw_url: &str) -> Result<(), String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Err("api_base 不能为空".to_string());
    }
    let uri: axum::http::Uri = trimmed
        .parse()
        .map_err(|e| format!("非法 api_base `{trimmed}`: {e}"))?;
    match uri.scheme_str() {
        Some(s) if s.eq_ignore_ascii_case("http") || s.eq_ignore_ascii_case("https") => {}
        other => {
            return Err(format!(
                "api_base 仅支持 http/https 协议（收到 `{other:?}`）"
            ));
        }
    }
    let Some(raw_host) = uri.host() else {
        return Err(format!("api_base 缺少主机名：`{trimmed}`"));
    };
    let host = raw_host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw_host);
    let lower_host = host.to_ascii_lowercase();
    if matches!(
        lower_host.as_str(),
        "metadata.google.internal" | "metadata.goog" | "instance-data"
    ) || lower_host.ends_with(".metadata.google.internal")
    {
        return Err(format!(
            "api_base 被 SSRF 守卫拒绝（云元数据端点）：`{trimmed}`"
        ));
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        let blocked = match ip {
            std::net::IpAddr::V4(v4) => is_blocked_api_base_ipv4(v4),
            std::net::IpAddr::V6(v6) => is_blocked_api_base_ipv6(v6),
        };
        if blocked {
            return Err(format!(
                "api_base 被 SSRF 守卫拒绝（链路本地/未指定/多播地址）：`{trimmed}`"
            ));
        }
    }
    Ok(())
}

/// 常量时间字符串比较（防时序侧信道逐字节猜 token）。
pub(super) fn constant_time_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.bytes()
        .zip(b.bytes())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// 解码 URL 查询参数中的 `%XX` 百分号编码（兼容前端 `encodeURIComponent(authToken)` 编码含 `+`/`/`/`=` 的令牌）。
pub(super) fn percent_decode_query_value(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| raw.to_string())
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 请求是否携带有效凭证。
///
/// `?token=` 查询参数**仅限 `GET /sessions/{id}/events`（SSE）**
/// （浏览器 `EventSource` 无法自定义请求头，这是唯一豁免场景）——查询串会
/// 落入反代访问日志/浏览器历史，POST/DELETE 等常规端点一律仅接受 Bearer
/// header，把泄漏面压到最小。
pub(super) fn request_authorized(req: &axum::extract::Request, expected: &str) -> bool {
    if let Some(v) = req.headers().get(axum::http::header::AUTHORIZATION)
        && let Ok(s) = v.to_str()
        && let Some(bearer) = s.strip_prefix("Bearer ")
    {
        return constant_time_eq(bearer, expected);
    }
    // 查询参数豁免：仅 `GET /sessions/{id}/events`（SSE）
    let path = req.uri().path();
    if req.method() != axum::http::Method::GET
        || !path.starts_with("/sessions/")
        || !path.ends_with("/events")
    {
        return false;
    }
    req.uri().query().is_some_and(|q| {
        q.split('&').any(|kv| {
            kv.split_once('=').is_some_and(|(k, v)| {
                k == "token" && constant_time_eq(&percent_decode_query_value(v), expected)
            })
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_guard_rejects_malformed_port_userinfo_and_bracket_spoofing() {
        assert!(is_allowed_host_header("localhost:3000", &[]));
        assert!(is_allowed_host_header("127.0.0.1:8080", &[]));
        assert!(is_allowed_host_header("[::1]:8080", &[]));
        assert!(is_allowed_host_header("[::1]", &[]));

        for spoofed in [
            "localhost:8080@evil.com",
            "localhost:evil",
            "localhost:0",
            "localhost:99999",
            "[::1]evil",
            "[::1]:evil",
            "localhost/evil",
            "evil.example.com",
            "",
        ] {
            assert!(
                !is_allowed_host_header(spoofed, &[]),
                "malformed or untrusted Host must be rejected: {spoofed:?}"
            );
        }
    }

    #[test]
    fn session_api_base_validator_blocks_ssrf_and_allows_legit_endpoints() {
        assert!(validate_session_api_base("https://api.openai.com/v1").is_ok());
        assert!(validate_session_api_base("http://127.0.0.1:11434").is_ok());
        assert!(validate_session_api_base("http://localhost:8000/v1").is_ok());

        for bad in [
            "",
            "file:///etc/passwd",
            "ftp://example.com/v1",
            "http://169.254.169.254/latest/meta-data/",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://[::ffff:169.254.169.254]/v1",
            "http://[64:ff9b::169.254.169.254]/v1",
            "http://[2002:a9fe:a9fe::1]/v1",
            "http://[::169.254.169.254]/v1",
            "http://[fd00:ec2::254]/v1",
            "http://224.0.0.1/v1",
            "http://[ff02::1]/v1",
            "http://0.0.0.0:8080/v1",
        ] {
            assert!(
                validate_session_api_base(bad).is_err(),
                "SSRF/invalid api_base must be rejected: {bad:?}"
            );
        }
    }
}
