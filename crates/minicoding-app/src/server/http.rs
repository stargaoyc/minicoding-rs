//! HTTP/SSE 路由与 handler。
//!
//! 基于 `axum` 0.8 实现 REST 风格 HTTP 接口，body 用 JSON（`serde_json::Value`）。
//! 端点契约见 `docs/api.md`：
//!
//! ```text
//! POST   /sessions                          → CreateSession
//! POST   /sessions/{id}/messages            → SendUserMessage（202，turn 异步执行）
//! POST   /sessions/{id}/cancel              → Cancel
//! POST   /sessions/{id}/undo                → Undo（Shadow Git 检查点回滚）
//! POST   /sessions/{id}/permission-mode     → SetPermissionMode（权限模式切换）
//! GET    /sessions                          → ListSessions
//! GET    /sessions/{id}                     → GetSession
//! GET    /sessions/{id}/events              → SSE 事件流（Last-Event-ID 恢复）
//! POST   /sessions/{id}/permissions/{pid}   → ResolvePermission
//! GET    /sessions/{id}/workspace           → WorkspaceRoot（工作区）
//! GET    /sessions/{id}/workspace/list      → WorkspaceList（单层，ignore 过滤）
//! GET    /sessions/{id}/workspace/read      → WorkspaceRead（≤ 64 KiB 截断）
//! GET    /sessions/{id}/workspace/diff      → WorkspaceDiff（Shadow Git 持久化差异）
//! POST   /sessions/{id}/workspace           → WorkspaceSwitch（Ask 审批）
//! ```
//!
//! Workspace 端点：只读浏览经 `resolve_path` 校验路径边界并对敏感文件应用脱敏；
//! 切换工作区经 `Runtime::switch_workdir` 审批并同步所有锚点。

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
use minicoding_core::policy::PermissionMode;
use minicoding_core::sandbox::SandboxPolicy;
use serde::Deserialize;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use tokio_stream::StreamExt;
use tower_http::services::{ServeDir, ServeFile};

#[path = "http_guard.rs"]
mod http_guard;
#[path = "http_types.rs"]
mod http_types;
#[cfg(test)]
use http_guard::constant_time_eq;
use http_guard::{
    apply_auth_guard, apply_host_guard, resolve_session_workdir, validate_session_api_base,
    validate_session_create_params,
};
#[cfg(test)]
use http_types::is_local_origin;
pub use http_types::{AppState, HttpError, ServerConfig, ServerConfigResponse};
use http_types::{
    CreateSessionBody, CreateSessionResponse, GetSessionResponse, ListSessionsResponse,
    ResolvePermissionBody, SetPermissionModeBody, UndoBody, build_cors_layer, parse_sse_block,
};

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

/// `SendUserMessage` 请求 body（支持多模态附件与 `context_hint`）。
#[derive(Debug, Deserialize)]
#[cfg_attr(feature = "ts", derive(ts_rs::TS))]
struct SendMessageBody {
    text: String,
    #[serde(default)]
    attachments: Vec<minicoding_core::model::Attachment>,
    #[serde(default)]
    context_hint: minicoding_core::model::ContextHint,
}

/// 构造 axum Router。
///
/// `web_dir` 设为 `Some(dir)` 时在 API/SSE 路由之外挂载 `ServeDir`（`--web`），
/// 未匹配静态文件的路径 fallback 到 `index.html`（SPA history 路由）。
/// `cors_origins` 空列表默认仅允许本机来源（`localhost`/`127.0.0.1`/`[::1]`）；
/// 非空时仅允许精确列出的来源（`--cors-origin`），不支持 `*` 通配。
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
        .route(
            "/sessions/{id}/model",
            post(crate::server::control_api::set_session_model),
        )
        .route(
            "/sessions/{id}/title",
            post(crate::server::control_api::set_session_title),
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
        // 项目工作区端点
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
        .route(
            "/config/probe-models",
            post(crate::server::control_api::probe_models),
        )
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

/// 启动 HTTP server（阻塞当前 task）。
///
/// # Errors
/// Server bind 失败或运行时错误时返回 `anyhow::Error`。
pub async fn serve(cfg: ServerConfig) -> anyhow::Result<()> {
    #[cfg(feature = "lsp-client")]
    let _lsp_guard = minicoding_tools::LspClientManager::shutdown_guard();

    let params = default_params(&cfg);
    let permission_timeout = Duration::from_secs(cfg.permission_timeout_sec);
    let mgr = Arc::new(SessionManager::new(params, permission_timeout));
    let state = AppState {
        mgr: Arc::clone(&mgr),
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
        .with_graceful_shutdown(server_shutdown_signal())
        .await
        .map_err(|e| anyhow::anyhow!("server 运行错误: {e}"))?;
    mgr.shutdown_all();
    Ok(())
}

/// 监听 Ctrl-C / Unix SIGTERM，触发 HTTP Server 优雅停机，确保 `_lsp_guard`、`_otel_guard` 与活跃会话干净收尾。
async fn server_shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
    tracing::info!("shutdown signal received, draining minicoding-server");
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
    validate_session_create_params(
        body.model.as_deref(),
        body.small_model.as_deref(),
        body.timeout_sec,
        body.turn_timeout_sec,
    )?;
    // Canonicalize & verify workdir is a directory off-thread via http_guard so OS sandbox anchors match C-03.
    let canonical_workdir = resolve_session_workdir(body.workdir.as_deref()).await?;
    let default = state.mgr.default_params();
    let requested_api_base = body
        .api_base
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(custom_base) = requested_api_base {
        validate_session_api_base(custom_base).map_err(|message| HttpError {
            status: axum::http::StatusCode::BAD_REQUEST,
            message,
        })?;
        let same_origin =
            crate::server::control_api::same_url_origin(custom_base, &default.api_base);
        // 非环回远程绑定禁止任意异源覆盖；本机模式亦禁止指向异源外部主机，
        // 防止服务端持有的云端 API Key（或 OS Keyring）被转发至第三方主机（C-04）。
        if !state.cfg.bind.ip().is_loopback() && !same_origin {
            return Err(HttpError {
                status: axum::http::StatusCode::FORBIDDEN,
                message: "远程绑定模式下禁止按请求覆盖 api_base，防止服务端 API Key 被重定向至第三方端点（C-04）".to_string(),
            });
        }
        if !same_origin && !minicoding_providers::is_loopback_api_base(custom_base) {
            return Err(HttpError {
                status: axum::http::StatusCode::FORBIDDEN,
                message: "禁止按请求将 api_base 指向异源外部主机，防止服务端 API Key 外泄（C-04）；如需切换远端网关请重启 `minicoding serve --api-base <url>`，本机环回端点可直接切换".to_string(),
            });
        }
    }
    // 仅当未覆盖或严格同源时沿用服务端 api_key；切往本机环回端点时一律剥离云端凭证（C-04）。
    let resolved_api_base =
        requested_api_base.map_or_else(|| default.api_base.clone(), str::to_owned);
    let resolved_api_key = if requested_api_base.is_some()
        && minicoding_providers::is_loopback_api_base(&resolved_api_base)
        && !crate::server::control_api::same_url_origin(&resolved_api_base, &default.api_base)
    {
        String::new()
    } else {
        default.api_key.clone()
    };
    let mut params = ServerRuntimeParams {
        provider_kind: body
            .provider
            .unwrap_or_else(|| default.provider_kind.clone()),
        provider_name: body.provider_name.or(default.provider_name.clone()),
        api_base: resolved_api_base,
        api_key: resolved_api_key,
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
    let status = session.actor.status();
    Ok(Json(GetSessionResponse {
        session_id,
        messages,
        tasks,
        turn_running: session.runtime.turn_running(),
        model: status.model,
        permission_mode: status.permission_mode,
        compacted_through_message_id: session.runtime.compacted_through_message_id(),
    }))
}

/// 校验用户消息或轮中纠偏请求体（text 与 attachments 不可同时为空，且严格校验附件数量与单图 4 MiB 上限，C-07）。
fn validate_send_message_body(body: &SendMessageBody, empty_msg: &str) -> Result<(), HttpError> {
    if body.text.trim().is_empty() && body.attachments.is_empty() {
        return Err(HttpError {
            status: axum::http::StatusCode::BAD_REQUEST,
            message: empty_msg.to_string(),
        });
    }
    if body.attachments.len() > 4 {
        return Err(HttpError {
            status: axum::http::StatusCode::BAD_REQUEST,
            message: "单条消息最多允许 4 个附件".to_string(),
        });
    }
    for att in &body.attachments {
        if let minicoding_core::model::Attachment::Image { mime, data } = att {
            if !minicoding_core::runtime::is_allowed_image_mime(mime) {
                return Err(HttpError {
                    status: axum::http::StatusCode::BAD_REQUEST,
                    message: format!(
                        "不支持的图片 MIME 类型 `{mime}`（仅允许 image/png, image/jpeg, image/webp, image/gif）"
                    ),
                });
            }
            if data.len() > minicoding_core::runtime::MAX_IMAGE_ATTACHMENT_BYTES {
                return Err(HttpError {
                    status: axum::http::StatusCode::PAYLOAD_TOO_LARGE,
                    message: "单张图片附件不能超过 4 MiB".to_string(),
                });
            }
        }
    }
    Ok(())
}

/// `POST /sessions/{id}/messages` — 发送用户消息（202 Accepted，turn 异步执行，结果走 SSE）。
#[allow(clippy::too_many_lines)]
async fn send_message(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Json(body): Json<SendMessageBody>,
) -> Result<(StatusCode, Json<serde_json::Value>), HttpError> {
    validate_send_message_body(&body, "消息内容不能为空")?;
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

/// `POST /sessions/{id}/steer` — 向运行中的会话注入 Mid-Turn Steering 纠偏指令（不取消当前工具，支持完整多模态附件）。
async fn steer_session(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
    Json(body): Json<SendMessageBody>,
) -> Result<(StatusCode, Json<serde_json::Value>), HttpError> {
    validate_send_message_body(&body, "纠偏消息内容不能为空")?;
    let session = state.mgr.get_or_load(&session_id).await?;
    session
        .actor
        .steer(minicoding_core::model::UserInput {
            text: body.text,
            attachments: body.attachments,
            context_hint: body.context_hint,
        })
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

/// `DELETE /sessions/{id}` — 删除会话（仅对内存活跃会话触发取消，避免冷会话被误懒加载 + 从 SQLite 主库删除）。
async fn delete_session(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> Result<Json<serde_json::Value>, HttpError> {
    let _ = state.mgr.cancel_if_loaded(&session_id);
    let removed = state.mgr.delete_persistent(&session_id).await;
    Ok(Json(serde_json::json!({ "deleted": removed })))
}
async fn cancel_turn(
    State(state): State<AppState>,
    Path(session_id): Path<String>,
) -> Result<Json<serde_json::Value>, HttpError> {
    state.mgr.cancel(&session_id).await?;
    Ok(Json(serde_json::json!({"ok": true})))
}

/// `POST /sessions/{id}/undo` — 回滚最近 n 步工作区改动（Shadow Git 单一引擎）。
///
/// 入口与 CLI `/undo` 一致：调用 `Runtime::undo_workspace`，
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

    // 回滚与进行中的 turn 互斥（工具写与回滚并发会互相覆盖，C-28/C-31）。
    // 统一走 `Runtime::undo_workspace`（Shadow Git 单一引擎 + 统一审计）。
    let report = {
        let _turn_guard = tokio::time::timeout(Duration::from_secs(60), session.turn_lock.lock())
            .await
            .map_err(|_| HttpError {
                status: StatusCode::CONFLICT,
                message: "会话忙：上一轮消息仍在处理中，请稍后再试".to_string(),
            })?;
        if session.is_closed() {
            return Err(SessionManagerError::NotFound(session_id).into());
        }
        session
            .runtime
            .undo_workspace(body.steps.max(1))
            .await
            .map_err(|e| {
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
/// 统一走 `PlanModeController::set_mode`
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
    // `PlanControllerHandle::set_mode` 已统一落盘 `AuditKind::PermissionResolved` 审计记录（单一事实源，避免重复写入）。
    tracing::info!(session = %session_id, to = ?mode, "permission mode switched via HTTP");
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

/// 生成 API 鉴权 token。委托 `core::util`（与 CLI/desktop 共用同一策略）。
#[must_use]
pub fn generate_auth_token() -> String {
    minicoding_core::util::generate_auth_token()
}

#[cfg(all(test, feature = "ts"))]
mod ts_export {
    use super::*;
    use std::path::Path;
    use ts_rs::TS;

    /// 显式按需导出 `minicoding-app` HTTP DTO 的 TypeScript 契约到 `crates/minicoding-web/src/api/generated/`。
    #[test]
    #[ignore = "run via `pnpm --dir crates/minicoding-web run gen-types`"]
    fn export_ts_bindings() -> Result<(), ts_rs::ExportError> {
        let out_dir =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../minicoding-web/src/api/generated");
        SendMessageBody::export_all_to(&out_dir)?;
        ServerConfigResponse::export_all_to(&out_dir)?;
        CreateSessionBody::export_all_to(&out_dir)?;
        CreateSessionResponse::export_all_to(&out_dir)?;
        ResolvePermissionBody::export_all_to(&out_dir)?;
        GetSessionResponse::export_all_to(&out_dir)?;
        ListSessionsResponse::export_all_to(&out_dir)?;
        Ok(())
    }

    /// `ts-rs` 零漂移守卫：确保仓库内 `GetSessionResponse.ts` 与 Rust 响应体声明精确一致。
    #[test]
    fn ts_bindings_match_checked_in_get_session_response_dts() {
        let decl = GetSessionResponse::decl();
        let gen_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../minicoding-web/src/api/generated/GetSessionResponse.ts");
        let checked_in = std::fs::read_to_string(&gen_path).expect("read GetSessionResponse.ts");
        assert!(
            checked_in.contains(&decl),
            "GetSessionResponse.ts drifted from ts-rs decl:\nexpected:\n{decl}\nactual:\n{checked_in}"
        );
    }
}

#[cfg(test)]
#[path = "http_tests.rs"]
mod tests;
