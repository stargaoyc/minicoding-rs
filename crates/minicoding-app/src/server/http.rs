//! HTTP/SSE 路由与 handler。
//!
//! 基于 `axum` 0.8 实现 REST 风格 HTTP 接口，body 用 JSON（`serde_json::Value`）。
//! 路由设计见 `docs/design.md` §24：
//!
//! ```text
//! POST   /sessions                          → CreateSession
//! POST   /sessions/{id}/messages            → SendUserMessage（202，turn 异步执行）
//! POST   /sessions/{id}/cancel              → Cancel
//! POST   /sessions/{id}/undo                → Undo（journal 回滚最近 n 批文件改动）
//! POST   /sessions/{id}/permission-mode     → SetPermissionMode（权限模式切换）
//! GET    /sessions                          → ListSessions
//! GET    /sessions/{id}                     → GetSession
//! GET    /sessions/{id}/events              → SSE 事件流（Last-Event-ID 恢复）
//! POST   /sessions/{id}/permissions/{pid}   → ResolvePermission
//! GET    /sessions/{id}/workspace           → WorkspaceRoot（工作区）
//! GET    /sessions/{id}/workspace/list      → WorkspaceList（单层，ignore 过滤）
//! GET    /sessions/{id}/workspace/read      → WorkspaceRead（≤ 64 KiB 截断）
//! GET    /sessions/{id}/workspace/diff      → WorkspaceDiff（journal 改动历史）
//! POST   /sessions/{id}/workspace           → WorkspaceSwitch（Ask 审批）
//! ```
//!
//! Workspace 端点见 `design.md` §26.9：只读浏览经 `resolve_path` 校验路径边界
//! 并对敏感文件应用脱敏；切换工作区经 `Runtime::switch_workdir` 审批并同步所有锚点。

use crate::server::runtime_builder::ServerRuntimeParams;
use crate::server::session_mgr::{SessionManager, SessionManagerError};
use crate::server::sse;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Json};
use axum::routing::{get, post};
use camino::Utf8PathBuf;
use minicoding_core::model::TurnOutcome;
use minicoding_core::policy::{Decision, PermissionMode};
use minicoding_core::sandbox::SandboxPolicy;
use serde::{Deserialize, Serialize};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio_stream::StreamExt;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::services::{ServeDir, ServeFile};

/// Server 配置（`serve` 子命令传入）。
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// 监听地址（如 `127.0.0.1:8080`）。
    pub bind: SocketAddr,
    /// 默认 LLM provider 类型（`openai`/`anthropic`/`ollama`）。
    pub provider_kind: String,
    /// 默认 provider 自定义显示名（`None` 回退到 `provider_kind`，与 CLI `--provider-name` 对齐）。
    pub provider_name: Option<String>,
    /// 默认 API base URL。
    pub api_base: String,
    /// 默认 API key（Ollama 可为空）。
    pub api_key: String,
    /// 默认模型名称。
    pub model: String,
    /// 默认工作目录。
    pub workdir: Utf8PathBuf,
    /// 默认系统 prompt。
    pub system: Option<String>,
    /// 权限交互超时（秒，默认 300）。
    pub permission_timeout_sec: u64,
    /// 静态资源目录（M9 `--web`，见 `design.md` §26.7）。
    ///
    /// 设为 `Some(dir)` 时，HTTP server 用 `ServeDir` 托管该目录下的静态文件
    /// （前端 SPA），`GET /` 返回 `index.html`，未匹配的路径 fallback 到
    /// `index.html`（SPA history 路由）。设为 `None` 时仅暴露 API/SSE 路由。
    pub web_dir: Option<Utf8PathBuf>,
    /// CORS 允许的来源列表（M9 `--cors-origin`，见 `design.md` §26.6）。
    ///
    /// 空列表 = 默认仅允许**本机来源**（`localhost`/`127.0.0.1`/`[::1]` 任意端口，S2 防浏览器
    /// drive-by）；非空列表 = 仅允许列出的精确来源。`*` 通配不支持。
    pub cors_origins: Vec<String>,
    /// API 鉴权 token（C-01 配套）。`Some(t)` = 除 `/health` 外全端点强制
    /// `Authorization: Bearer <t>` 或 `?token=<t>`（`EventSource` 专用）；
    /// `None` = 关闭鉴权（调用方须向用户输出红字警告并记审计语义风险）。
    pub auth_token: Option<String>,
    /// 默认安全预设（`auto`/`read-only`/`external-sandbox`/`full-access`）。
    pub preset: String,
    /// LLM 请求超时（秒，默认 120）。
    pub timeout_sec: u64,
    /// LLM 请求最大重试（默认 3，C-13 bounded retries）。
    pub max_retries: u32,
    /// 小 LLM 模型名（摘要/压缩降本，`None` 不启用，见 `design.md` §3.8）。
    pub small_model: Option<String>,
    /// 单 turn 超时（秒，默认 600）。
    pub turn_timeout_sec: u64,
    /// 上下文压缩开关（默认开启，C-18 软约束）。
    pub compress: bool,
}

/// 构造默认 `ServerRuntimeParams`（从 `ServerConfig` 派生）。
fn default_params(cfg: &ServerConfig) -> ServerRuntimeParams {
    let mut params = ServerRuntimeParams {
        provider_kind: cfg.provider_kind.clone(),
        provider_name: cfg.provider_name.clone(),
        api_base: cfg.api_base.clone(),
        api_key: cfg.api_key.clone(),
        model: cfg.model.clone(),
        workdir: cfg.workdir.clone(),
        system: cfg.system.clone(),
        permission_mode: PermissionMode::Default,
        sandbox_policy: SandboxPolicy::WorkspaceWrite {
            workdir: cfg.workdir.clone(),
            writable: Vec::new(),
        },
        timeout_sec: cfg.timeout_sec,
        max_retries: cfg.max_retries,
        small_model: cfg.small_model.clone(),
        turn_timeout_sec: cfg.turn_timeout_sec,
        compress: cfg.compress,
    };
    // `--preset` 覆盖默认模式与沙箱策略（C-22：full-access 打印 red 警告）
    if let Ok((mode, policy, warning)) = build_preset_policy(&cfg.preset, &cfg.workdir) {
        params.permission_mode = mode;
        params.sandbox_policy = policy;
        if let Some(w) = warning {
            eprintln!("\x1b[31m{w}\x1b[0m");
        }
    }
    params
}

/// 共享状态（注入到 axum `State`）。
#[derive(Clone)]
pub struct AppState {
    pub mgr: Arc<SessionManager>,
    /// server 默认配置快照（`GET /config` 返回，供前端设置面板加载真实默认值）。
    pub cfg: ServerConfig,
}

/// `GET /config` 响应（server 当前默认配置，不含 API key，C-04）。
#[derive(Debug, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "../../minicoding-web/src/api/generated/")
)]
pub struct ServerConfigResponse {
    provider_kind: String,
    provider_name: Option<String>,
    api_base: String,
    model: String,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    timeout_sec: u64,
    max_retries: u32,
    small_model: Option<String>,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    turn_timeout_sec: u64,
    compress: bool,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    permission_timeout_sec: u64,
    preset: String,
    /// 配置修订号（防陈旧写：前端保存前锁定基准，config.toml 实时值）。
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    config_revision: u64,
}

/// `CreateSession` 请求 body。
#[derive(Debug, Deserialize, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "../../minicoding-web/src/api/generated/")
)]
struct CreateSessionBody {
    #[serde(default)]
    provider: Option<String>,
    /// 自定义 provider 显示名（覆盖 server 默认，`None` 用 `default_params.provider_name`）。
    #[serde(default)]
    provider_name: Option<String>,
    #[serde(default)]
    api_base: Option<String>,
    /// C-04：接受但**忽略**（wire 兼容旧客户端）——凭证由 server 持有，
    /// 不经前端传入。传入时打 warn。
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    workdir: Option<String>,
    #[serde(default)]
    system: Option<String>,
    #[serde(default)]
    permission_mode: Option<PermissionMode>,
    /// 安全预设（`auto`/`read-only`/`external-sandbox`/`full-access`，见 `Preset`）。
    /// `full-access` = 沙箱外全自动运行（仅受信容器内，C-22 red 警告）。
    #[serde(default)]
    preset: Option<String>,
    /// 高危预设（`full-access`/`external-sandbox`）的二次确认字段（C-22）：
    /// UI 弹出红色警告确认后置 true 回传；缺失或 false 时请求被拒。
    #[serde(default)]
    confirm_danger: Option<bool>,
    /// Plan 模式（C-25：先规划后执行，写 `plan.md` + 子任务拆分，仅只读工具可用）。
    /// `true` 时会话初始 `PermissionMode` 为 `Plan`（客户端显式 `body.permission_mode`
    /// 优先于本开关）。
    #[serde(default)]
    plan_mode: bool,
    /// LLM 请求超时（秒，覆盖 server 默认）。
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    timeout_sec: Option<u64>,
    /// LLM 请求最大重试（覆盖 server 默认）。
    #[serde(default)]
    max_retries: Option<u32>,
    /// 小 LLM 模型名（摘要/压缩降本，`None` 继承 server 默认，见 `design.md` §3.8）。
    #[serde(default)]
    small_model: Option<String>,
    /// 单 turn 超时（秒，覆盖 server 默认）。
    #[serde(default)]
    turn_timeout_sec: Option<u64>,
    /// 上下文压缩开关（覆盖 server 默认，C-18 软约束）。
    #[serde(default)]
    compress: Option<bool>,
}

/// `CreateSession` 响应。
#[derive(Debug, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "../../minicoding-web/src/api/generated/")
)]
struct CreateSessionResponse {
    session_id: String,
}

/// `SendUserMessage` 请求 body（支持多模态附件与 `context_hint`，RFC-0005 Track D）。
#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "../../minicoding-web/src/api/generated/")
)]
struct SendMessageBody {
    text: String,
    #[serde(default)]
    attachments: Vec<minicoding_core::model::Attachment>,
    #[serde(default)]
    context_hint: minicoding_core::model::ContextHint,
}

/// `ResolvePermission` 请求 body。
#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "../../minicoding-web/src/api/generated/")
)]
struct ResolvePermissionBody {
    decision: Decision,
}

/// `GetSession` 响应。
#[derive(Debug, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "../../minicoding-web/src/api/generated/")
)]
struct GetSessionResponse {
    session_id: String,
    messages: Vec<minicoding_core::model::Message>,
    /// 任务列表快照（`task_state`，见 `SessionManager`）。
    tasks: Vec<minicoding_core::model::Task>,
    /// 当前是否有 turn 在运行（SSE 断线/页面刷新后前端据此恢复
    /// `isStreaming`；同时是新消息打断卡死 turn 的判定依据）。
    turn_running: bool,
}

/// `ListSessions` 响应。
#[derive(Debug, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "../../minicoding-web/src/api/generated/")
)]
struct ListSessionsResponse {
    sessions: Vec<minicoding_core::model::SessionMeta>,
}

/// HTTP 错误响应（实现 `IntoResponse`，handler 用 `Result<T, HttpError>` 返回）。
#[derive(Debug)]
pub struct HttpError {
    pub status: StatusCode,
    pub message: String,
}

impl IntoResponse for HttpError {
    fn into_response(self) -> axum::response::Response {
        (
            self.status,
            Json(serde_json::json!({"error": self.message})),
        )
            .into_response()
    }
}

impl From<SessionManagerError> for HttpError {
    fn from(e: SessionManagerError) -> Self {
        let status = match &e {
            SessionManagerError::NotFound(_) | SessionManagerError::PermissionNotFound(_) => {
                StatusCode::NOT_FOUND
            }
            SessionManagerError::AlreadyExists(_) | SessionManagerError::TurnInProgress(_) => {
                StatusCode::CONFLICT
            }
            SessionManagerError::BuildFailed(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self {
            status,
            message: e.to_string(),
        }
    }
}

/// 本机来源判定（解析 URI host 精确匹配，防 `http://localhost.evil.com` 伪装）。
fn is_local_origin(origin: &axum::http::HeaderValue, _parts: &axum::http::request::Parts) -> bool {
    origin
        .to_str()
        .ok()
        .and_then(|s| axum::http::Uri::try_from(s).ok())
        .and_then(|uri| uri.host().map(str::to_string))
        .is_some_and(|host| matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]"))
}

/// 构造 CORS 层（收紧：方法仅 GET/POST/DELETE，请求头仅
/// Authorization/Content-Type，补 Vary: Origin）。
fn build_cors_layer(cors_origins: &[String]) -> CorsLayer {
    use axum::http::Method;
    use axum::http::header::{AUTHORIZATION, CONTENT_TYPE, ORIGIN};
    let methods = [Method::GET, Method::POST, Method::DELETE];
    let headers = [AUTHORIZATION, CONTENT_TYPE];
    if cors_origins.is_empty() {
        CorsLayer::new()
            .allow_origin(AllowOrigin::predicate(is_local_origin))
            .allow_methods(methods)
            .allow_headers(headers)
            .vary([ORIGIN])
    } else {
        let origins: Vec<_> = cors_origins
            .iter()
            .filter_map(|s| {
                if let Ok(h) = s.parse::<axum::http::HeaderValue>() {
                    Some(h)
                } else {
                    tracing::warn!(
                        origin = %s,
                        "CORS 来源解析失败（非法 HeaderValue），已丢弃"
                    );
                    None
                }
            })
            .collect();
        if origins.is_empty() {
            tracing::warn!("所有自定义 CORS 来源均解析失败，回退本机来源策略");
            return CorsLayer::new()
                .allow_origin(AllowOrigin::predicate(is_local_origin))
                .allow_methods(methods)
                .allow_headers(headers)
                .vary([ORIGIN]);
        }
        CorsLayer::new()
            .allow_origin(AllowOrigin::list(origins))
            .allow_methods(methods)
            .allow_headers(headers)
            .vary([ORIGIN])
    }
}

/// 构造 axum Router。
///
/// `web_dir` 设为 `Some(dir)` 时在 API/SSE 路由之外挂载 `ServeDir`（M9 `--web`，
/// 见 `design.md` §26.7），未匹配静态文件的路径 fallback 到 `index.html`（SPA
/// history 路由）。
///
/// `cors_origins` 空列表 = 默认仅允许**本机来源**（`localhost`/`127.0.0.1`/`[::1]`，任意
/// 端口——开发默认，S2 防浏览器 drive-by）；非空 = 仅允许列出的精确来源
/// （生产部署，M9 `--cors-origin`，见 `design.md` §26.6）。`*` 通配不再支持。
fn build_router(
    state: AppState,
    web_dir: Option<&Utf8PathBuf>,
    cors_origins: &[String],
    auth_token: Option<&str>,
) -> Router {
    let cors = build_cors_layer(cors_origins);

    let api_routes = Router::new()
        .route("/sessions", post(create_session).get(list_sessions))
        .route("/sessions/{id}", get(get_session).delete(delete_session))
        .route("/sessions/{id}/messages", post(send_message))
        .route("/sessions/{id}/steer", post(steer_session))
        .route(
            "/sessions/{id}/compact",
            post(crate::server::control_api::compact_session),
        )
        .route(
            "/sessions/{id}/context",
            get(crate::server::control_api::context_breakdown),
        )
        .route(
            "/sessions/{id}/rewind",
            post(crate::server::control_api::rewind_session),
        )
        .route(
            "/sessions/{id}/redo-rewind",
            post(crate::server::control_api::redo_rewind_session),
        )
        .route(
            "/sessions/{id}/cost",
            get(crate::server::control_api::session_cost),
        )
        .route("/sessions/{id}/cancel", post(cancel_turn))
        .route("/sessions/{id}/undo", post(undo_session))
        .route("/sessions/{id}/permission-mode", post(set_permission_mode))
        .route("/sessions/{id}/events", get(sse_events))
        .route(
            "/sessions/{id}/permissions/pending",
            get(pending_permissions),
        )
        .route("/sessions/{id}/permissions/{pid}", post(resolve_permission))
        //  项目工作区（见 `docs/design.md` §26.9）
        .route(
            "/sessions/{id}/workspace",
            get(crate::server::workspace::workspace_root)
                .post(crate::server::workspace::workspace_switch),
        )
        .route(
            "/sessions/{id}/workspace/list",
            get(crate::server::workspace::workspace_list),
        )
        .route(
            "/sessions/{id}/workspace/read",
            get(crate::server::workspace::workspace_read),
        )
        .route(
            "/sessions/{id}/workspace/diff",
            get(crate::server::workspace::workspace_diff),
        )
        .route("/config", get(server_config))
        .route("/metrics", get(prometheus_metrics))
        .route("/health", get(health));

    // 鉴权中间件与 Host 头守卫仅包裹 API 路由，不拦截 `--web` 静态资源（SPA 入口与 JS/CSS）
    let api_routes = apply_auth_guard(api_routes, auth_token);
    let api_routes = apply_host_guard(api_routes, cors_origins);

    let app = if let Some(dir) = web_dir {
        let serve_dir = ServeDir::new(dir).fallback(ServeFile::new(dir.join("index.html")));
        Router::new().merge(api_routes).fallback_service(serve_dir)
    } else {
        Router::new().merge(api_routes)
    };

    // 请求体上限 24 MiB（C-07 防 OOM，同时容纳前端经 JSON byte array 提交的 4 MiB 单张图片附件 ~16 MiB）
    app.layer(axum::extract::DefaultBodyLimit::max(24 * 1024 * 1024))
        .layer(cors)
        .with_state(state)
}

/// 为 API 路由挂载可选 Bearer/SSE 鉴权中间件（`auth_token == None` 时直通）。
fn apply_auth_guard(routes: Router<AppState>, auth_token: Option<&str>) -> Router<AppState> {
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
fn apply_host_guard(routes: Router<AppState>, cors_origins: &[String]) -> Router<AppState> {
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
fn extract_allowed_hosts(cors_origins: &[String]) -> Vec<String> {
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
fn strip_host_port(host: &str) -> &str {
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
fn is_allowed_host_header(host: &str, extra_allowed: &[String]) -> bool {
    let bare = strip_host_port(host).to_ascii_lowercase();
    if matches!(bare.as_str(), "localhost" | "127.0.0.1" | "::1") {
        return true;
    }
    extra_allowed.iter().any(|allowed| allowed == &bare)
}

/// 常量时间字符串比较（防时序侧信道逐字节猜 token）。
fn constant_time_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.bytes()
        .zip(b.bytes())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// 请求是否携带有效凭证。
///
/// `?token=` 查询参数**仅限 SSE 事件端点**
/// （浏览器 `EventSource` 无法自定义请求头，这是唯一豁免场景）——查询串会
/// 落入反代访问日志/浏览器历史，POST/DELETE 等常规端点一律仅接受 Bearer
/// header，把泄漏面压到最小。
fn request_authorized(req: &axum::extract::Request, expected: &str) -> bool {
    if let Some(v) = req.headers().get(axum::http::header::AUTHORIZATION)
        && let Ok(s) = v.to_str()
        && let Some(bearer) = s.strip_prefix("Bearer ")
    {
        return constant_time_eq(bearer, expected);
    }
    // 查询参数豁免：仅 `/sessions/{id}/events`（SSE）
    let path = req.uri().path();
    if !path.starts_with("/sessions/") || !path.ends_with("/events") {
        return false;
    }
    req.uri().query().is_some_and(|q| {
        q.split('&').any(|kv| {
            kv.split_once('=')
                .is_some_and(|(k, v)| k == "token" && constant_time_eq(v, expected))
        })
    })
}

/// 启动 HTTP server（阻塞当前 task）。
///
/// # Errors
/// Server bind 失败或运行时错误时返回 `anyhow::Error`。
pub async fn serve(cfg: ServerConfig) -> anyhow::Result<()> {
    let params = default_params(&cfg);
    let permission_timeout = Duration::from_secs(cfg.permission_timeout_sec);
    let mgr = Arc::new(SessionManager::new(params, permission_timeout));
    let state = AppState {
        mgr,
        cfg: cfg.clone(),
    };

    if cfg.auth_token.is_none() {
        tracing::warn!(
            "API 鉴权已禁用（auth_token=None）：本机任意进程可读取会话、代答权限、执行命令"
        );
    }
    let app = build_router(
        state,
        cfg.web_dir.as_ref(),
        &cfg.cors_origins,
        cfg.auth_token.as_deref(),
    );
    let listener = tokio::net::TcpListener::bind(&cfg.bind)
        .await
        .map_err(|e| anyhow::anyhow!("bind {addr} 失败: {e}", addr = cfg.bind))?;
    // 输出实际监听地址（端口 0 时由 OS 分配）。：
    // 追加**机读行** `MINICODING_LISTENING_PORT=<port>`——desktop sidecar 此前
    // 依赖 rfind(':') 启发式解析 tracing 日志文本，stdout fmt layer 未关 ANSI
    // 时色码即可破坏提取。机读行与 `SERVER_TOKEN=` 同风格，解析方优先匹配。
    let local_addr = listener
        .local_addr()
        .map_err(|e| anyhow::anyhow!("获取监听地址失败: {e}"))?;
    println!("MINICODING_LISTENING_PORT={}", local_addr.port());
    tracing::info!(addr = %local_addr, web_dir = ?cfg.web_dir, "minicoding-server 启动");
    axum::serve(listener, app)
        .await
        .map_err(|e| anyhow::anyhow!("server 运行错误: {e}"))?;
    Ok(())
}

// ─── Handlers ───────────────────────────────────────────────────────────────

/// `GET /health` — 健康检查。
async fn health() -> &'static str {
    "ok"
}

/// `GET /config` — 返回 server 当前默认配置（不含 API key，C-04）。
async fn server_config(State(state): State<AppState>) -> Json<ServerConfigResponse> {
    let c = &state.cfg;
    let config_revision = tokio::task::spawn_blocking(|| {
        minicoding_core::config::load_config().map_or(0, |cfg| cfg.revision)
    })
    .await
    .unwrap_or(0);
    Json(ServerConfigResponse {
        provider_kind: c.provider_kind.clone(),
        provider_name: c.provider_name.clone(),
        api_base: c.api_base.clone(),
        model: c.model.clone(),
        timeout_sec: c.timeout_sec,
        max_retries: c.max_retries,
        small_model: c.small_model.clone(),
        turn_timeout_sec: c.turn_timeout_sec,
        compress: c.compress,
        permission_timeout_sec: c.permission_timeout_sec,
        preset: c.preset.clone(),
        config_revision,
    })
}

/// `POST /sessions` — 创建新会话。
async fn create_session(
    State(state): State<AppState>,
    Json(body): Json<CreateSessionBody>,
) -> Result<Json<CreateSessionResponse>, HttpError> {
    // Canonicalize workdir up front so OS sandbox anchors match application-level C-03 checks.
    let canonical_workdir: Option<camino::Utf8PathBuf> = body
        .workdir
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(|wd| {
            let canon = std::fs::canonicalize(wd).map_err(|_| HttpError {
                status: axum::http::StatusCode::BAD_REQUEST,
                message: format!(
                    "工作目录不存在或不可访问：{wd}（请检查路径拼写，或使用目录选择器选择真实存在的目录）"
                ),
            })?;
            camino::Utf8PathBuf::from_path_buf(canon).map_err(|_| HttpError {
                status: axum::http::StatusCode::BAD_REQUEST,
                message: format!("工作目录非 UTF-8：{wd}"),
            })
        })
        .transpose()?;
    let default = state.mgr.default_params();
    let mut params = ServerRuntimeParams {
        provider_kind: body
            .provider
            .unwrap_or_else(|| default.provider_kind.clone()),
        provider_name: body.provider_name.or(default.provider_name.clone()),
        api_base: body.api_base.unwrap_or_else(|| default.api_base.clone()),
        api_key: default.api_key.clone(),
        model: body.model.unwrap_or_else(|| default.model.clone()),
        workdir: canonical_workdir.unwrap_or_else(|| default.workdir.clone()),
        system: body.system.or(default.system.clone()),
        permission_mode: body.permission_mode.unwrap_or(default.permission_mode),
        sandbox_policy: default.sandbox_policy.clone(),
        timeout_sec: body.timeout_sec.unwrap_or(default.timeout_sec),
        max_retries: body.max_retries.unwrap_or(default.max_retries),
        small_model: body.small_model.or(default.small_model.clone()),
        turn_timeout_sec: body.turn_timeout_sec.unwrap_or(default.turn_timeout_sec),
        compress: body.compress.unwrap_or(default.compress),
    };
    // 自定义 workdir 会话必须同步重锚定 OS 沙箱
    // 策略——默认策略内嵌服务端 workdir，不重锚则 landlock/Seatbelt 对
    // shell.run 子进程的可写根与应用层 C-03 失配（Web/Desktop 主路径故障：
    // 每次写文件被内核拒绝 + 沙箱拒绝计数误触发 C-30 熔断）。
    params.sandbox_policy = params.sandbox_policy.with_workdir(&params.workdir);
    // C-04：api_key 字段接受但忽略——凭证由 server 持有，不经前端传入
    if body.api_key.as_deref().is_some_and(|k| !k.is_empty()) {
        tracing::warn!("CreateSessionBody.api_key ignored (C-04: credentials are server-held)");
    }

    // preset 解析（会话级覆盖）：`full-access` 强制 `BypassPermissions` 全自动 +
    // `DangerFullAccess` 沙箱外运行（C-22：显式选定 + red 警告，见 build_preset_policy）
    if let Some(preset_str) = body.preset.as_deref() {
        // C-22：高危预设需请求体显式二次确认（UI 先弹红色警告框），仅日志不够
        ensure_danger_preset_confirmed(preset_str, body.confirm_danger)?;
        let (mode, policy, warning) = build_preset_policy(preset_str, &params.workdir)?;
        // body.permission_mode 显式指定时优先于 preset 的默认模式
        if params.permission_mode == PermissionMode::Default {
            params.permission_mode = mode;
        }
        params.sandbox_policy = policy;
        if let Some(w) = warning {
            tracing::warn!("{w}");
        }
    }
    // Plan 模式（C-25：先规划后执行）：`plan_mode` 请求且未显式指定模式时生效
    if body.plan_mode && params.permission_mode == PermissionMode::Default {
        params.permission_mode = PermissionMode::Plan;
    }
    // C-22: BypassPermissions requires explicit confirmation regardless of how it was requested.
    if params.permission_mode == PermissionMode::BypassPermissions
        && body.confirm_danger != Some(true)
    {
        return Err(HttpError {
            status: axum::http::StatusCode::BAD_REQUEST,
            message: "权限模式 `bypass_permissions` 属高危配置（C-22）：全部副作用免弹窗 \
                      自动放行。请在 UI 确认红色警告后在请求体携带 \"confirm_danger\": true 重试"
                .to_string(),
        });
    }

    let session = state.mgr.create_session(Some(params))?;
    let session_id = session.session_id().clone();
    Ok(Json(CreateSessionResponse { session_id }))
}

/// 高危预设清单（C-22：沙箱降级或权限全自动）。
const DANGER_PRESETS: &[&str] = &["full-access", "external-sandbox"];

/// C-22：高危预设必须携带 `confirm_danger: true`（UI 红色警告确认后回传）。
///
/// # Errors
/// 高危预设未确认时返回 400 与引导信息。
fn ensure_danger_preset_confirmed(
    preset: &str,
    confirm_danger: Option<bool>,
) -> Result<(), HttpError> {
    if DANGER_PRESETS.contains(&preset) && confirm_danger != Some(true) {
        return Err(HttpError {
            status: axum::http::StatusCode::BAD_REQUEST,
            message: format!(
                "预设 `{preset}` 属高危配置（C-22）：沙箱降级/权限全自动。\
                 请在 UI 确认红色警告后在请求体携带 \"confirm_danger\": true 重试"
            ),
        });
    }
    Ok(())
}

/// 解析安全预设为 `(PermissionMode, SandboxPolicy, 警告信息)`。
///
/// - `auto`：默认（`WorkspaceWrite` 工作区内可写，其余 Ask）；
/// - `read-only`：`ReadOnly`（文件只读，命令/网络仍 Ask）；
/// - `external-sandbox`：`ExternalSandbox`（依赖容器/外部沙箱隔离，C-22）；
/// - `full-access`：`DangerFullAccess` + `BypassPermissions` 全自动——沙箱外运行，
///   仅受信隔离容器内使用（C-22：red 警告 + 显式选定；API 传参视为显式选定，
///   返回警告供调用方/日志展示）。
/// # Errors
/// 未知预设名时返回 400（可选值见函数体 `match`）。
pub fn build_preset_policy(
    preset: &str,
    workdir: &Utf8PathBuf,
) -> Result<(PermissionMode, SandboxPolicy, Option<String>), HttpError> {
    match preset {
        "auto" => Ok((
            PermissionMode::Default,
            SandboxPolicy::WorkspaceWrite {
                workdir: workdir.clone(),
                writable: Vec::new(),
            },
            None,
        )),
        "read-only" => Ok((PermissionMode::Default, SandboxPolicy::ReadOnly, None)),
        "external-sandbox" => Ok((
            PermissionMode::Default,
            SandboxPolicy::ExternalSandbox,
            None,
        )),
        "full-access" => Ok((
            PermissionMode::BypassPermissions,
            SandboxPolicy::DangerFullAccess,
            // 复用 `Preset::warning_text()` 作为 C-22 风险警告单一事实源。
            minicoding_core::policy::Preset::FullAccess
                .warning_text()
                .map(ToOwned::to_owned),
        )),
        other => Err(HttpError {
            status: axum::http::StatusCode::BAD_REQUEST,
            message: format!(
                "未知预设 `{other}`，可选：auto / read-only / external-sandbox / full-access"
            ),
        }),
    }
}

/// `GET /metrics` — Prometheus text format 快照。
///
/// 纳入鉴权（与业务端点一致）；监控侧配 token 拉取。
async fn prometheus_metrics() -> impl IntoResponse {
    let body = minicoding_core::metrics::snapshot_prometheus();
    (
        StatusCode::OK,
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
}

/// `GET /sessions` — 列出所有会话（内存活跃 + 磁盘历史合并，异步非阻塞）。
async fn list_sessions(State(state): State<AppState>) -> Json<ListSessionsResponse> {
    let sessions = state.mgr.list_sessions_async().await;
    Json(ListSessionsResponse { sessions })
}

/// `GET /sessions/{id}` — 获取会话详情（含消息与任务快照）。
async fn get_session(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> Result<Json<GetSessionResponse>, HttpError> {
    let session = state.mgr.get_or_load(&session_id).await?;
    let messages = session
        .runtime
        .storage()
        .load(&session.runtime.session().id)
        .await
        .map_err(|e| SessionManagerError::BuildFailed(e.to_string()))?;
    let tasks = session
        .task_state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    Ok(Json(GetSessionResponse {
        session_id,
        messages,
        tasks,
        turn_running: session.runtime.turn_running(),
    }))
}

/// `POST /sessions/{id}/messages` — 发送用户消息（202 Accepted，turn 异步执行，结果走 SSE）。
#[allow(clippy::too_many_lines)]
async fn send_message(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Json(body): Json<SendMessageBody>,
) -> Result<(StatusCode, Json<serde_json::Value>), HttpError> {
    // text 与 attachments 不能同时为空；强校验附件数量与单图上限（C-07 防 OOM）。
    if body.text.trim().is_empty() && body.attachments.is_empty() {
        return Err(HttpError {
            status: axum::http::StatusCode::BAD_REQUEST,
            message: "消息内容不能为空".to_string(),
        });
    }
    if body.attachments.len() > 4 {
        return Err(HttpError {
            status: axum::http::StatusCode::BAD_REQUEST,
            message: "单条消息最多允许 4 个附件".to_string(),
        });
    }
    for att in &body.attachments {
        if let minicoding_core::model::Attachment::Image { data, .. } = att
            && data.len() > minicoding_core::runtime::MAX_IMAGE_ATTACHMENT_BYTES
        {
            return Err(HttpError {
                status: axum::http::StatusCode::PAYLOAD_TOO_LARGE,
                message: "单张图片附件不能超过 4 MiB".to_string(),
            });
        }
    }
    //  （C-07）：排队 turn 上限——`try_acquire_owned` 失败即 429（客户端
    // 稍后重试），防止每次 POST spawn 的 task 无限堆积阻塞在 turn_lock。
    let session = state.mgr.get_or_load(&session_id).await?;
    let Ok(permit) = session.turn_queue.clone().try_acquire_owned() else {
        return Err(HttpError {
            status: axum::http::StatusCode::TOO_MANY_REQUESTS,
            message: "会话 turn 队列已满（最多 1 个运行中 + 4 个排队），请稍后重试".to_string(),
        });
    };
    //  预占取消卡死 turn——若旧 turn 卡死（LLM 请求挂起/工具挂起，
    // 前端已无流式反馈），新消息排队在 `turn_lock` 上永不执行（用户反馈
    // "卡死之后再输入对话就立刻结束"）。此处先 graceful 取消在运行的 turn
    //（C-13：已落盘消息保留，`Runtime::cancel` 幂等——无 turn 运行时直接
    // 返回），新 turn 才能尽快获得 `turn_lock` 执行。
    if session.runtime.turn_running() {
        tracing::warn!(session = %session_id, "preempting running turn for new user message");
        let _ = state.mgr.cancel(&session_id).await;
    }
    // 后台执行 turn：spawn 到 tokio runtime，错误记日志（结果走 SSE）。
    // permit 随 task 持有至 turn 结束（drop 释放信号量）。
    let mgr = state.mgr.clone();
    let sid = session_id.clone();
    let user_input = minicoding_core::model::UserInput {
        text: body.text,
        attachments: body.attachments,
        context_hint: body.context_hint,
    };
    tokio::spawn(async move {
        let _permit = permit;
        match SessionManager::send_user_input_boxed(mgr, sid.clone(), user_input).await {
            Ok(TurnOutcome::Finished(msg)) => {
                tracing::info!(session = %sid, chars = msg.text().chars().count(), "turn finished");
            }
            Ok(TurnOutcome::Interrupted(msg)) => {
                tracing::info!(session = %sid, "turn interrupted");
                drop(msg);
            }
            Ok(TurnOutcome::Failed(e)) => {
                tracing::error!(session = %sid, error = %e, "turn failed");
            }
            Err(e) => {
                tracing::error!(session = %sid, error = %e, "send_message failed");
            }
        }
    });
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({ "accepted": true })),
    ))
}

/// `POST /sessions/{id}/steer` — 向运行中的会话注入 Mid-Turn Steering 纠偏指令（不取消当前工具）。
async fn steer_session(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Json(body): Json<SendMessageBody>,
) -> Result<(StatusCode, Json<serde_json::Value>), HttpError> {
    if body.text.trim().is_empty() {
        return Err(HttpError {
            status: StatusCode::BAD_REQUEST,
            message: "纠偏消息内容不能为空".to_string(),
        });
    }
    let session = state.mgr.get_or_load(&session_id).await?;
    session
        .actor
        .steer(minicoding_core::model::UserInput::from_text(body.text))
        .await
        .map_err(|e| HttpError {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            message: e.to_string(),
        })?;
    Ok((
        StatusCode::ACCEPTED,
        Json(serde_json::json!({ "steered": true })),
    ))
}

/// `DELETE /sessions/{id}` — 删除会话。
///
/// 仅从活跃会话表移除并关闭其事件通道；磁盘上的会话文件（消息日志/事件流）
/// 保留（数据不可逆删除须独立审计设计，见 roadmap）。此前
/// `SessionManager::delete` 为死代码，无任何 HTTP 入口。
/// 删除前先取消 in-flight turn（evict 路径有
/// `try_lock` 跳过，DELETE 无此检查——正在运行的 turn 被删除后 token 发往已销毁
/// 的通道导致岔路错误）。
async fn delete_session(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> Result<Json<serde_json::Value>, HttpError> {
    let _ = state.mgr.cancel(&session_id).await;
    let removed = state.mgr.delete(&session_id);
    Ok(Json(serde_json::json!({ "deleted": removed })))
}
async fn cancel_turn(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> Result<Json<serde_json::Value>, HttpError> {
    state.mgr.cancel(&session_id).await?;
    Ok(Json(serde_json::json!({"ok": true})))
}

/// `Undo` 请求 body。
#[derive(Debug, Deserialize)]
struct UndoBody {
    /// 回滚最近 `steps` 批（turn 粒度）文件改动；缺省 1；0 视为 1
    /// （与 `Journal::undo` / CLI `/undo` 语义一致）。
    #[serde(default)]
    steps: usize,
}

/// `SetPermissionMode` 请求 body。
#[derive(Debug, Deserialize)]
struct SetPermissionModeBody {
    /// 目标权限模式（`default`/`accept_edits`/`plan`/`auto`/`bypass_permissions`）。
    mode: PermissionMode,
    /// 升级到 `bypass_permissions` 时必带（C-22 二次确认）。
    #[serde(default)]
    confirm_danger: Option<bool>,
}

/// `POST /sessions/{id}/undo` — 回滚最近 n 批文件改动。
///
/// 入口与 CLI `/undo` 一致：`Runtime` 注入的 `Journal::undo`
/// （server 端由 `runtime_builder` 注入 `FileChangeJournal`，见其 §11b）。
/// 冲突文件不强行覆盖，记入 `failed_files` 返回（C-28）；
/// 反向恢复落审计（C-28/AGENTS.md §5.5）。
///
/// # Errors
/// 会话不存在返回 404；journal 未启用返回 501；路径越界返回 403（C-03）；
/// 无可撤销条目/冲突返回 409；IO 失败返回 500。
async fn undo_session(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Json(body): Json<UndoBody>,
) -> Result<Json<serde_json::Value>, HttpError> {
    let session = state.mgr.get_or_load(&session_id).await?;
    let journal = session.runtime.journal().ok_or_else(|| HttpError {
        status: StatusCode::NOT_IMPLEMENTED,
        message: "journal 未启用".to_string(),
    })?;

    // 回滚与进行中的 turn 互斥（工具写与回滚并发会互相覆盖，C-28/C-31）。
    // 60s 上限对齐 workspace_switch：turn 卡住时快速失败而非无界排队。
    let report = {
        let _turn_guard = tokio::time::timeout(Duration::from_secs(60), session.turn_lock.lock())
            .await
            .map_err(|_| HttpError {
                status: StatusCode::CONFLICT,
                message: "会话忙：上一轮消息仍在处理中，请稍后再试".to_string(),
            })?;
        journal.undo(body.steps.max(1)).await.map_err(|e| {
            use minicoding_core::model::JournalError;
            // 错误映射：越界 403（C-03 语义暴露给前端）、无可撤销/冲突 409、IO 500
            let status = match &e {
                JournalError::PathEscaped(_) => StatusCode::FORBIDDEN,
                JournalError::NoEntries | JournalError::Conflict(_) => StatusCode::CONFLICT,
                JournalError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
            };
            HttpError {
                status,
                message: e.to_string(),
            }
        })?
    };

    // C-28：/undo 反向恢复也落审计（摘要级别，不记录文件内容）
    let rec = minicoding_core::storage::AuditRecord {
        ts: time::OffsetDateTime::now_utc(),
        session: session.runtime.session().id.clone(),
        kind: minicoding_core::storage::AuditKind::ToolCall,
        tool: Some("undo".to_string()),
        decision: None,
        detail: format!(
            "http undo: steps={} undone_entries={} restored={} conflicts={}",
            body.steps.max(1),
            report.undone_entries,
            report.restored_files.len(),
            report.failed_files.len(),
        ),
    };
    if let Err(e) = session.runtime.audit().record(rec).await {
        tracing::warn!(error = %e, "undo audit record failed");
    }

    Ok(Json(serde_json::json!({
        "undone_entries": report.undone_entries,
        "restored_files": report
            .restored_files
            .iter()
            .map(std::string::ToString::to_string)
            .collect::<Vec<_>>(),
        "failed_files": report
            .failed_files
            .iter()
            .map(|(p, reason)| serde_json::json!({ "path": p.to_string(), "reason": reason }))
            .collect::<Vec<_>>(),
    })))
}

/// `POST /sessions/{id}/permission-mode` — 切换权限模式。
///
/// 入口与 NDJSON `SetPermissionMode` 命令一致：`PlanModeController::set_mode`
/// （内部持久化 `PermissionModeChanged` 并广播事件——事件经会话 sequencer 获得
/// seq 后推送 SSE 客户端）。`set_mode` 本身不返回错误；未知 `mode` 字符串由
/// JSON 反序列化拒绝（axum Json rejection → 422）。
///
/// # Errors
/// 会话不存在返回 404。
async fn set_permission_mode(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Json(body): Json<SetPermissionModeBody>,
) -> Result<Json<serde_json::Value>, HttpError> {
    // 升级到 BypassPermissions 与会话创建同门控
    // （C-22：显式选定 + 二次确认）。降级方向（离开 Bypass）无需确认。
    let session = state.mgr.get_or_load(&session_id).await?;
    if body.mode == PermissionMode::BypassPermissions && body.confirm_danger != Some(true) {
        return Err(HttpError {
            status: axum::http::StatusCode::BAD_REQUEST,
            message: "权限模式 `bypass_permissions` 属高危配置（C-22）：全部副作用免弹窗 \
                      自动放行。请在 UI 确认红色警告后携带 \"confirm_danger\": true 重试"
                .to_string(),
        });
    }
    let mode = body.mode;
    session
        .actor
        .set_permission_mode(mode)
        .await
        .map_err(|e| HttpError {
            status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            message: e.to_string(),
        })?;
    tracing::info!(session = %session_id, to = ?mode, "permission mode switched via HTTP");
    // 权限模式变更落审计（AGENTS.md §5.5）。
    let audit_rec = minicoding_core::storage::AuditRecord {
        ts: time::OffsetDateTime::now_utc(),
        session: session_id.clone(),
        kind: minicoding_core::storage::AuditKind::PermissionResolved,
        tool: None,
        decision: Some(format!("mode_switch:{mode:?}")),
        detail: "permission mode switched via HTTP endpoint".to_string(),
    };
    if let Err(e) = session.runtime.audit().record(audit_rec).await {
        tracing::warn!(error = %e, "permission-mode switch audit failed (best-effort)");
    }
    Ok(Json(serde_json::json!({ "ok": true, "mode": mode })))
}

/// `GET /sessions/{id}/events` — SSE 事件流。
async fn sse_events(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
) -> Result<Sse<impl tokio_stream::Stream<Item = Result<SseEvent, Infallible>>>, HttpError> {
    let session = state.mgr.get_or_load(&session_id).await?;

    let headers = headers.clone();
    let header = headers.get("last-event-id").and_then(|v| v.to_str().ok());
    //  畸形 Last-Event-ID（非数字）视为无 cursor——回退全量重放
    // 会让历史 permission_requested 重放导致弹窗 pid 错乱。
    let last_seq = sse::parse_last_event_id(header);
    let stream = match last_seq {
        Some(seq) => {
            // 断线重连（浏览器 EventSource 自动携带 Last-Event-ID）：从断点恢复重放
            sse::sse_stream(session, seq)
        }
        None => {
            // 首次连接 / 畸形 cursor：只推新事件，不回放历史（历史
            // permission_requested 若重放会让前端弹窗 pid 错乱，见 sse.rs::sse_live）
            sse::sse_live(session)
        }
    };
    let mapped = stream.map(|item| {
        let sse_str = item.unwrap_or_default();
        Ok::<_, Infallible>(parse_sse_block(&sse_str))
    });

    Ok(Sse::new(mapped).keep_alive(KeepAlive::default()))
}

/// `POST /sessions/{id}/permissions/{pid}` — 解析权限请求。
async fn resolve_permission(
    State(state): State<AppState>,
    Path((session_id, permission_id)): Path<(String, String)>,
    Json(body): Json<ResolvePermissionBody>,
) -> Result<Json<serde_json::Value>, HttpError> {
    state
        .mgr
        .resolve_permission(&session_id, &permission_id, body.decision)
        .await?;
    Ok(Json(serde_json::json!({"ok": true})))
}

/// `GET /sessions/{id}/permissions/pending` — 未决权限请求快照。
///
/// SSE 断线/页面刷新后，前端拉取此快照恢复权限弹窗（`PermissionRequested`
/// 是瞬态事件，重连重放不可用，见 `sse.rs` 模块注释）。
async fn pending_permissions(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> Result<Json<serde_json::Value>, HttpError> {
    let session = state.mgr.get_or_load(&session_id).await?;
    let pending =
        crate::server::prompter::list_pending_permissions(&session.pending_permissions).await;
    Ok(Json(serde_json::json!({"pending": pending})))
}

// ─── Helpers ────────────────────────────────────────────────────────────────

/// 解析预格式化的 SSE 块为 `axum::response::sse::Event`。
fn parse_sse_block(block: &str) -> SseEvent {
    let mut id = None;
    let mut event_name = None;
    let mut data = String::new();

    for line in block.lines() {
        if let Some(rest) = line.strip_prefix("id: ") {
            id = Some(rest.to_string());
        } else if let Some(rest) = line.strip_prefix("event: ") {
            event_name = Some(rest.to_string());
        } else if let Some(rest) = line.strip_prefix("data: ") {
            if !data.is_empty() {
                data.push('\n');
            }
            data.push_str(rest);
        }
    }

    let mut sse_event = SseEvent::default().data(data);
    if let Some(name) = event_name {
        sse_event = sse_event.event(name);
    }
    if let Some(seq) = id {
        sse_event = sse_event.id(seq);
    }
    sse_event
}

/// 生成 API 鉴权 token。委托 `core::util`（与 CLI/desktop 共用同一策略）。
#[must_use]
pub fn generate_auth_token() -> String {
    minicoding_core::util::generate_auth_token()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;

    // ── ：danger preset 二次确认 ──

    #[test]
    fn danger_preset_without_confirm_rejected() {
        for preset in ["full-access", "external-sandbox"] {
            let err = ensure_danger_preset_confirmed(preset, None).expect_err("应拒绝");
            assert_eq!(err.status, axum::http::StatusCode::BAD_REQUEST);
            assert!(err.message.contains("confirm_danger"), "{}", err.message);
            let err =
                ensure_danger_preset_confirmed(preset, Some(false)).expect_err("false 也应拒绝");
            assert_eq!(err.status, axum::http::StatusCode::BAD_REQUEST);
        }
    }

    #[test]
    fn danger_preset_with_confirm_accepted() {
        for preset in DANGER_PRESETS {
            ensure_danger_preset_confirmed(preset, Some(true)).expect("确认后应放行");
        }
    }

    #[test]
    fn safe_presets_need_no_confirm() {
        for preset in ["auto", "read-only"] {
            ensure_danger_preset_confirmed(preset, None).expect("安全预设无需确认");
        }
    }

    // ── ：本机来源判定 ──

    fn origin_header(s: &str) -> axum::http::HeaderValue {
        axum::http::HeaderValue::from_str(s).expect("header")
    }
    fn parts() -> axum::http::request::Parts {
        axum::http::Request::builder()
            .body(())
            .expect("req")
            .into_parts()
            .0
    }

    #[test]
    fn local_origins_allowed_any_port() {
        let p = parts();
        for o in [
            "http://localhost",
            "http://localhost:5173",
            "http://127.0.0.1:8080",
            "http://[::1]:3000",
        ] {
            assert!(is_local_origin(&origin_header(o), &p), "{o} 应允许");
        }
    }

    // ── ：鉴权中间件 ──

    use axum::body::Body;
    use axum::http::header::AUTHORIZATION;
    use tower::ServiceExt;

    /// 构造带鉴权的测试 app（SessionManager 用假 provider 参数，不发起真实请求）。
    fn test_app(auth_token: Option<&str>) -> axum::Router {
        test_router(auth_token, "")
    }

    /// 可离线创建会话的测试路由（api_key 非空，避免触发 keyring fallback）。
    fn offline_app() -> axum::Router {
        test_router(None, "sk-test")
    }

    fn test_router(auth_token: Option<&str>, api_key: &str) -> axum::Router {
        let cfg = ServerConfig {
            bind: "127.0.0.1:0".parse().expect("bind"),
            provider_kind: "openai".into(),
            provider_name: None,
            api_base: "http://localhost:1".into(),
            api_key: api_key.to_string(),
            model: "test-model".into(),
            workdir: camino::Utf8PathBuf::from("."),
            system: None,
            permission_timeout_sec: 1,
            web_dir: None,
            cors_origins: Vec::new(),
            auth_token: auth_token.map(str::to_string),
            preset: "auto".into(),
            timeout_sec: 1,
            max_retries: 1,
            small_model: None,
            turn_timeout_sec: 1,
            compress: false,
        };
        let params = crate::server::ServerRuntimeParams {
            provider_kind: cfg.provider_kind.clone(),
            provider_name: None,
            api_base: cfg.api_base.clone(),
            api_key: api_key.to_string(),
            model: cfg.model.clone(),
            workdir: cfg.workdir.clone(),
            system: None,
            permission_mode: minicoding_core::policy::PermissionMode::Default,
            sandbox_policy: minicoding_core::sandbox::SandboxPolicy::ReadOnly,
            timeout_sec: 1,
            max_retries: 1,
            small_model: None,
            turn_timeout_sec: 1,
            compress: false,
        };
        let mgr = Arc::new(SessionManager::new(params, Duration::from_secs(1)));
        build_router(AppState { mgr, cfg }, None, &[], auth_token)
    }

    #[tokio::test]
    async fn auth_required_without_token() {
        let app = test_app(Some("secret-token"));
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/sessions")
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "无 token 应 401");
    }

    #[tokio::test]
    async fn auth_bearer_token_accepted() {
        let _lock = ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let _guard = EnvGuard::set(dir.path().to_str().expect("utf8 path"));
        let app = test_app(Some("secret-token"));
        let req = axum::http::Request::builder()
            .uri("/sessions")
            .header(AUTHORIZATION, "Bearer secret-token")
            .body(Body::empty())
            .expect("req");
        let resp = app.oneshot(req).await.expect("resp");
        assert_eq!(resp.status(), StatusCode::OK, "正确 Bearer token 应放行");
    }

    #[tokio::test]
    async fn host_header_blocks_dns_rebinding_and_allows_localhost() {
        let app = test_app(None);
        let evil_req = axum::http::Request::builder()
            .uri("/health")
            .header(axum::http::header::HOST, "evil.attacker.com:8080")
            .body(Body::empty())
            .expect("req");
        let resp = app.oneshot(evil_req).await.expect("resp");
        assert_eq!(
            resp.status(),
            StatusCode::FORBIDDEN,
            "非本机 Host 头应被 DNS Rebinding 守卫拦截"
        );

        let app2 = test_app(None);
        let ok_req = axum::http::Request::builder()
            .uri("/health")
            .header(axum::http::header::HOST, "127.0.0.1:8080")
            .body(Body::empty())
            .expect("req");
        let resp2 = app2.oneshot(ok_req).await.expect("resp");
        assert_eq!(resp2.status(), StatusCode::OK, "本机 Host 头应放行");
    }

    #[tokio::test]
    async fn auth_query_token_accepted_for_sse() {
        let _lock = ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let _guard = EnvGuard::set(dir.path().to_str().expect("utf8 path"));
        let app = test_app(Some("secret-token"));
        // ?token= 豁免仅限 SSE 事件端点（EventSource 无法自定义 header）
        let req = axum::http::Request::builder()
            .uri("/sessions/s1/events?token=secret-token")
            .body(Body::empty())
            .expect("req");
        let resp = app.oneshot(req).await.expect("resp");
        assert!(
            resp.status() != StatusCode::UNAUTHORIZED,
            "SSE 端点 ?token= 应通过认证（会话不存在是另一回事）"
        );
    }

    #[tokio::test]
    async fn auth_query_token_rejected_for_non_sse() {
        let app = test_app(Some("secret-token"));
        // 非 SSE 端点不再接受 query token（泄漏面收缩）
        let req = axum::http::Request::builder()
            .uri("/config?token=secret-token")
            .body(Body::empty())
            .expect("req");
        let resp = app.oneshot(req).await.expect("resp");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "?token= 仅限 SSE");
    }

    #[tokio::test]
    async fn health_exempt_from_auth() {
        let app = test_app(Some("secret-token"));
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/health")
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(resp.status(), StatusCode::OK, "/health 免鉴权（liveness）");
    }

    #[tokio::test]
    async fn no_auth_config_allows_all() {
        let _lock = ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let _guard = EnvGuard::set(dir.path().to_str().expect("utf8 path"));
        let app = test_app(None);
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/sessions")
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_ne!(
            resp.status(),
            StatusCode::UNAUTHORIZED,
            "关闭鉴权时不应 401"
        );
    }

    #[tokio::test]
    async fn metrics_endpoint_requires_auth_and_renders_prometheus() {
        // 无 token → 401
        let app = test_app(Some("secret-token"));
        let resp = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/metrics")
                    .body(Body::empty())
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

        // 带 token → 200 + Prometheus text format（先注入一个计数）
        minicoding_core::metrics::set_active_sessions(1);
        let app = test_app(Some("secret-token"));
        let req = axum::http::Request::builder()
            .uri("/metrics")
            .header(AUTHORIZATION, "Bearer secret-token")
            .body(Body::empty())
            .expect("req");
        let resp = app.oneshot(req).await.expect("resp");
        assert_eq!(resp.status(), StatusCode::OK);
        let ct = resp
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        assert!(ct.contains("text/plain"), "content-type: {ct}");
        let body = String::from_utf8(
            axum::body::to_bytes(resp.into_body(), usize::MAX)
                .await
                .expect("body")
                .to_vec(),
        )
        .expect("utf8");
        assert!(
            body.starts_with("# TYPE minicoding_active_sessions") || body.contains("# TYPE "),
            "应含 TYPE 注释行: {body}"
        );
    }

    #[test]
    fn constant_time_eq_basic() {
        assert!(constant_time_eq("abc", "abc"));
        assert!(!constant_time_eq("abc", "abx"));
        assert!(!constant_time_eq("abc", "ab"));
    }

    #[test]
    fn non_local_origins_rejected() {
        let p = parts();
        for o in [
            "https://evil.com",
            "http://localhost.evil.com",
            "http://evil-localhost.com",
            "null",
        ] {
            assert!(!is_local_origin(&origin_header(o), &p), "{o} 应拒绝");
        }
    }

    // ── Undo / SetPermissionMode / 202 响应体端点测试 ──

    use crate::server::test_support::{ENV_LOCK, EnvGuard};

    /// 发送 JSON POST 请求。
    async fn post_json(app: axum::Router, uri: &str, body: &str) -> axum::response::Response {
        let req = axum::http::Request::builder()
            .method("POST")
            .uri(uri)
            .header(axum::http::header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .expect("req");
        app.oneshot(req).await.expect("resp")
    }

    /// 读 JSON 响应体。
    async fn resp_json(resp: axum::response::Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .expect("body");
        serde_json::from_slice(&bytes).expect("json")
    }

    /// 隔离环境下建离线 app 并创建一个真实会话。
    /// 返回 `(app, session_id, keep)`——`keep` 持有临时目录与 env guard，
    /// 生命周期覆盖整个测试（SessionManager 构造时捕获路径，中途不可删目录）。
    async fn setup_session() -> (axum::Router, String, (tempfile::TempDir, EnvGuard)) {
        let dir = tempfile::tempdir().expect("创建临时目录");
        let dir_str = dir
            .path()
            .to_str()
            .expect("tempdir 路径应为 UTF-8")
            .to_string();
        let guard = EnvGuard::set(&dir_str);
        let app = offline_app();
        let resp = post_json(app.clone(), "/sessions", "{}").await;
        assert_eq!(resp.status(), StatusCode::OK, "create_session 应成功");
        let id = resp_json(resp).await["session_id"]
            .as_str()
            .expect("session_id")
            .to_string();
        (app, id, (dir, guard))
    }

    #[tokio::test]
    async fn send_message_202_body_has_no_residual_fields() {
        let _lock = ENV_LOCK.lock().await;
        let (app, sid, _keep) = setup_session().await;
        let resp = post_json(
            app,
            &format!("/sessions/{sid}/messages"),
            r#"{"text":"hi"}"#,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let v = resp_json(resp).await;
        assert_eq!(v, serde_json::json!({"accepted": true}), "响应体: {v}");
    }

    #[tokio::test]
    async fn undo_nonexistent_session_returns_404() {
        let _lock = ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("创建临时目录");
        let dir_str = dir.path().to_str().expect("utf8").to_string();
        let _guard = EnvGuard::set(&dir_str);
        let app = offline_app();
        let resp = post_json(app, "/sessions/01NOPE/undo", r#"{"steps":1}"#).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn undo_on_fresh_session_conflicts_with_no_entries() {
        // 空 journal → JournalError::NoEntries → 409（无可撤销条目）
        let _lock = ENV_LOCK.lock().await;
        let (app, sid, _keep) = setup_session().await;
        let resp = post_json(app, &format!("/sessions/{sid}/undo"), r#"{"steps":1}"#).await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let v = resp_json(resp).await;
        assert!(
            v["error"]
                .as_str()
                .unwrap_or_default()
                .contains("no entries"),
            "错误信息应含 no entries: {v}"
        );
    }

    #[tokio::test]
    async fn set_permission_mode_roundtrip_and_invalid_mode_rejected() {
        let _lock = ENV_LOCK.lock().await;
        let (app, sid, _keep) = setup_session().await;

        // 合法模式：200 + ok + 回显 mode
        let resp = post_json(
            app.clone(),
            &format!("/sessions/{sid}/permission-mode"),
            r#"{"mode":"plan"}"#,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let v = resp_json(resp).await;
        assert_eq!(v["ok"], serde_json::json!(true));
        assert_eq!(v["mode"], serde_json::json!("plan"));

        // 非法模式字符串：JSON 反序列化拒绝 → 422（axum Json rejection 对
        // "语法合法但取值非法" 的默认状态码，仍属 4xx 客户端错误）
        let resp = post_json(
            app,
            &format!("/sessions/{sid}/permission-mode"),
            r#"{"mode":"nonsense"}"#,
        )
        .await;
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }
}
