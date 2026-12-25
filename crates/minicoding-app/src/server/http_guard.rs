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
            Some(strip_host_port(authority).to_ascii_lowercase())
        })
        .collect()
}

/// 剥离 `Host` 头的端口后缀（兼容 IPv6 `[::1]:8080` 与 IPv4/域名 `localhost:8080`）。
pub(super) fn strip_host_port(host: &str) -> &str {
    let trimmed = host.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            return &rest[..end];
        }
        return trimmed;
    }
    trimmed.split(':').next().unwrap_or(trimmed)
}

/// 校验 HTTP `Host` 头（防 DNS Rebinding / Host Header Spoofing）：
/// 默认仅允许本机环回主机名（`localhost` / `127.0.0.1` / `::1`）或显式 `--cors-origin` 声明的主机。
pub(super) fn is_allowed_host_header(host: &str, extra_allowed: &[String]) -> bool {
    let bare = strip_host_port(host).to_ascii_lowercase();
    if matches!(bare.as_str(), "localhost" | "127.0.0.1" | "::1") {
        return true;
    }
    extra_allowed.iter().any(|allowed| allowed == &bare)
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
