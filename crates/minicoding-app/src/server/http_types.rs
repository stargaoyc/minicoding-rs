//! HTTP/SSE Server 配置、请求/响应 DTO、错误映射与 CORS/SSE 辅助（自 `server/http.rs` 拆分）。

use crate::server::session_mgr::{SessionManager, SessionManagerError};
use axum::http::StatusCode;
use axum::response::sse::Event as SseEvent;
use axum::response::{IntoResponse, Json};
use camino::Utf8PathBuf;
use minicoding_core::policy::{Decision, PermissionMode};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::sync::Arc;
use tower_http::cors::{AllowOrigin, CorsLayer};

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
    /// 静态资源目录（`--web`），设为 `Some(dir)` 时托管前端 SPA。
    pub web_dir: Option<Utf8PathBuf>,
    /// CORS 允许的来源列表（`--cors-origin`），空列表默认仅允许本机来源。
    pub cors_origins: Vec<String>,
    /// API 鉴权 token；`None` = 关闭鉴权（仅限本机隔离环境）。
    pub auth_token: Option<String>,
    /// 默认安全预设（`auto`/`read-only`/`external-sandbox`/`full-access`）。
    pub preset: String,
    /// LLM 请求超时（秒，默认 120）。
    pub timeout_sec: u64,
    /// LLM 请求最大重试（默认 3，C-13）。
    pub max_retries: u32,
    /// 小 LLM 模型名（摘要/压缩降本，`None` 不启用）。
    pub small_model: Option<String>,
    /// 单 turn 超时（秒，默认 600）。
    pub turn_timeout_sec: u64,
    /// 上下文压缩开关（默认开启）。
    pub compress: bool,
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
    pub(super) provider_kind: String,
    pub(super) provider_name: Option<String>,
    pub(super) api_base: String,
    pub(super) model: String,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub(super) timeout_sec: u64,
    pub(super) max_retries: u32,
    pub(super) small_model: Option<String>,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub(super) turn_timeout_sec: u64,
    pub(super) compress: bool,
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub(super) permission_timeout_sec: u64,
    pub(super) preset: String,
    /// 配置修订号（防陈旧写：前端保存前锁定基准，config.toml 实时值）。
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub(super) config_revision: u64,
}

/// `CreateSession` 请求 body。
#[derive(Debug, Deserialize, Default)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "../../minicoding-web/src/api/generated/")
)]
pub(super) struct CreateSessionBody {
    #[serde(default)]
    pub(super) provider: Option<String>,
    #[serde(default)]
    pub(super) provider_name: Option<String>,
    #[serde(default)]
    pub(super) api_base: Option<String>,
    /// C-04：接受但忽略（兼容旧客户端）——凭证由 server 持有，不经前端传入。
    #[serde(default)]
    pub(super) api_key: Option<String>,
    #[serde(default)]
    pub(super) model: Option<String>,
    #[serde(default)]
    pub(super) workdir: Option<String>,
    #[serde(default)]
    pub(super) system: Option<String>,
    #[serde(default)]
    pub(super) permission_mode: Option<PermissionMode>,
    #[serde(default)]
    pub(super) preset: Option<String>,
    #[serde(default)]
    pub(super) confirm_danger: Option<bool>,
    #[serde(default)]
    pub(super) plan_mode: bool,
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub(super) timeout_sec: Option<u64>,
    #[serde(default)]
    pub(super) max_retries: Option<u32>,
    #[serde(default)]
    pub(super) small_model: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "ts", ts(type = "number"))]
    pub(super) turn_timeout_sec: Option<u64>,
    #[serde(default)]
    pub(super) compress: Option<bool>,
}

/// `CreateSession` 响应。
#[derive(Debug, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "../../minicoding-web/src/api/generated/")
)]
pub(super) struct CreateSessionResponse {
    pub(super) session_id: String,
}

/// `ResolvePermission` 请求 body。
#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "../../minicoding-web/src/api/generated/")
)]
pub(super) struct ResolvePermissionBody {
    pub(super) decision: Decision,
}

/// `GetSession` 响应。
#[derive(Debug, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "../../minicoding-web/src/api/generated/")
)]
pub(super) struct GetSessionResponse {
    pub(super) session_id: String,
    pub(super) messages: Vec<minicoding_core::model::Message>,
    pub(super) tasks: Vec<minicoding_core::model::Task>,
    pub(super) turn_running: bool,
}

/// `ListSessions` 响应。
#[derive(Debug, Serialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
#[cfg_attr(
    feature = "ts",
    ts(export, export_to = "../../minicoding-web/src/api/generated/")
)]
pub(super) struct ListSessionsResponse {
    pub(super) sessions: Vec<minicoding_core::model::SessionMeta>,
}

/// `Undo` 请求 body。
#[derive(Debug, Deserialize)]
pub(super) struct UndoBody {
    #[serde(default)]
    pub(super) steps: usize,
}

/// `SetPermissionMode` 请求 body。
#[derive(Debug, Deserialize)]
pub(super) struct SetPermissionModeBody {
    pub(super) mode: PermissionMode,
    #[serde(default)]
    pub(super) confirm_danger: Option<bool>,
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
pub(super) fn is_local_origin(
    origin: &axum::http::HeaderValue,
    _parts: &axum::http::request::Parts,
) -> bool {
    origin
        .to_str()
        .ok()
        .and_then(|s| axum::http::Uri::try_from(s).ok())
        .and_then(|uri| uri.host().map(str::to_string))
        .is_some_and(|host| matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]"))
}

/// 构造 CORS 层（方法仅 GET/POST/DELETE，请求头仅 Authorization/Content-Type，附 `Vary: Origin`）。
pub(super) fn build_cors_layer(cors_origins: &[String]) -> CorsLayer {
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

/// 解析预格式化的 SSE 块为 `axum::response::sse::Event`。
pub(super) fn parse_sse_block(block: &str) -> SseEvent {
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
