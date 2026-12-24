//! ACP v1 stdio 适配器：支持 Zed / `JetBrains` 等编辑器嵌入。
//!
//! 自动探测客户端传输帧（标准 ACP v1 NDJSON 与旧版 `Content-Length` 帧），
//! 支持 `initialize`、`session/new`、`session/load`、`session/list`、`session/close`、`session/delete`、
//! `session/prompt`、`session/set_mode`、`session/cancel` 与双向 `session/request_permission`。

use crate::server::prompter::PendingPermissions;
use crate::server::runtime_builder::ServerRuntimeParams;
use crate::server::session_mgr::{SessionManager, SessionManagerError};
use minicoding_core::model::TurnOutcome;
use minicoding_core::policy::PromptOption;
use minicoding_protocol::event::EventKind;
use minicoding_protocol::jsonrpc::{Error as RpcError, Id, Notification, Response, Version};
use std::collections::HashMap;
use std::sync::Arc;
#[cfg(test)]
use tokio::io::AsyncReadExt;
use tokio::io::{AsyncWrite, BufReader};
use tokio::sync::Mutex;

#[path = "acp_wire.rs"]
mod wire;
use wire::{
    AgentCapabilities, AgentInfo, CancelParams, NewConversationParams, PromptParams,
    ResolvePermissionParams, SetModeParams, SharedWireFormat, WireFormat,
    build_acp_permission_request, build_acp_v1_session_update, build_legacy_session_update,
    next_agent_request_id, parse_acp_permission_outcome, read_message_auto, write_framed,
};

/// ACP 适配器错误。
#[derive(Debug, thiserror::Error)]
pub enum AcpError {
    /// stdin/stdout IO 错误。
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    /// JSON 序列化/反序列化错误。
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    /// `SessionManager` 错误。
    #[error("session manager error: {0}")]
    Session(#[from] SessionManagerError),
    /// 客户端发送了格式错误的帧（缺 `Content-Length`、长度不匹配等）。
    #[error("frame error: {0}")]
    Frame(String),
    /// 协议参数校验失败（如 C-22 二次确认缺失）。
    #[error("protocol error: {0}")]
    Protocol(String),
    /// 客户端发了 `shutdown`，主循环应退出。
    #[error("client requested shutdown")]
    Shutdown,
}

/// 共享 stdout writer（`Mutex` 保护，避免 event forwarder 与 main loop 交叉写）。
type SharedStdout = Arc<Mutex<Box<dyn AsyncWrite + Send + Unpin>>>;

/// 启动 ACP server：从 stdin 读 JSON-RPC 消息，向 stdout 写响应/通知。
///
/// 阻塞当前 task，直到 stdin EOF、客户端发 `shutdown`、或发生不可恢复错误。
///
/// # Errors
/// - 帧解析错误（缺 `Content-Length`、长度不匹配）；
/// - stdin/stdout IO 错误；
/// - `SessionManager` 内部错误（透传为 JSON-RPC error response，不退出主循环）。
///
/// # 设计要点
///
/// - **不阻塞于单个 turn**：`prompt` 在后台 task 中执行，主循环继续读 stdin——
///   客户端可在 turn 进行中发送 `cancel` 或 `resolvePermission`；
/// - **流式通知**：`prompt` 期间通过 `session/update` 通知推送 `EventDto`，
///   客户端可实时渲染 token / 工具进度 / 权限请求；
/// - **复用 wire types**：`EventDto` 直接序列化为 `session/update` 的 `params.update` 字段，
///   不重复定义。
pub async fn serve_acp(mgr: Arc<SessionManager>) -> Result<(), AcpError> {
    #[cfg(feature = "lsp-client")]
    let _lsp_guard = minicoding_tools::LspClientManager::shutdown_guard();

    let stdout: Box<dyn AsyncWrite + Send + Unpin> = Box::new(tokio::io::stdout());
    let stdout: SharedStdout = Arc::new(Mutex::new(stdout));
    let wire_fmt = Arc::new(SharedWireFormat::new(WireFormat::Ndjson));

    // turn 互斥门——并发 `prompt` 串行化，单订阅者单转发，避免双份事件。
    let turn_gate: std::sync::Arc<tokio::sync::Mutex<()>> =
        std::sync::Arc::new(tokio::sync::Mutex::new(()));

    // 读 stdin 的 task 与消息消费循环分离：`prompt` 在 turn 期间阻塞，但仍须
    // 消费后续权限应答（标准 ACP v1 JSON-RPC Response 或 legacy `resolvePermission`）与 `cancel` 通知。
    let (msg_tx, mut msg_rx) = tokio::sync::mpsc::channel::<serde_json::Value>(16);
    let reader_stdout = stdout.clone();
    let reader_wire = wire_fmt.clone();
    let reader_task = tokio::spawn(async move {
        let mut reader = BufReader::new(tokio::io::stdin());
        let mut format_locked = false;
        loop {
            match read_message_auto(&mut reader).await {
                Ok((payload, detected)) => {
                    if !format_locked {
                        reader_wire.set(detected);
                        format_locked = true;
                    }
                    if payload.is_empty() {
                        continue;
                    }
                    // 解析为通用 JSON-RPC 消息（Request / Notification / Response）
                    let msg: serde_json::Value = match serde_json::from_slice(&payload) {
                        Ok(v) => v,
                        Err(e) => {
                            write_parse_error(&reader_stdout, reader_wire.get(), e).await?;
                            continue;
                        }
                    };
                    if msg_tx.send(msg).await.is_err() {
                        break;
                    }
                }
                Err(AcpError::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    tracing::info!("ACP stdin EOF, exiting");
                    break;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "ACP read_message failed");
                    break;
                }
            }
        }
        Ok::<(), AcpError>(())
    });

    while let Some(msg) = msg_rx.recv().await {
        if let Err(e) = dispatch_message_with_wire(
            mgr.clone(),
            &stdout,
            wire_fmt.get(),
            &mut msg_rx,
            turn_gate.clone(),
            &msg,
        )
        .await
        {
            if matches!(e, AcpError::Shutdown) {
                tracing::info!("ACP client requested shutdown, exiting main loop");
                return Ok(());
            }
            tracing::warn!(error = %e, "ACP dispatch failed");
        }
    }

    // stdin EOF：reader task 应已结束；join 回收（不传播错误，进程将退出）
    let _ = reader_task.await;
    Ok(())
}

/// 读一条 ACP 消息（自动兼容标准 ACP v1 NDJSON 行与 `Content-Length` 帧）。
#[cfg(test)]
async fn read_message<R>(reader: &mut BufReader<R>) -> Result<Vec<u8>, AcpError>
where
    R: AsyncReadExt + Unpin,
{
    read_message_auto(reader).await.map(|(payload, _)| payload)
}

/// 写一条 ACP 消息（兼容单测辅助：默认 Content-Length 帧）。
#[cfg(test)]
async fn write_message(stdout: &SharedStdout, payload: &[u8]) -> Result<(), AcpError> {
    write_framed(stdout, WireFormat::ContentLength, payload).await
}

/// 写一条 JSON-RPC 消息（按当前线格式自动序列化并写出）。
async fn write_jsonrpc<T: serde::Serialize>(
    stdout: &SharedStdout,
    format: WireFormat,
    msg: &T,
) -> Result<(), AcpError> {
    let json = serde_json::to_vec(msg)?;
    write_framed(stdout, format, &json).await
}

/// 写 parse error 响应（无法获取 request id）。
async fn write_parse_error(
    stdout: &SharedStdout,
    format: WireFormat,
    e: serde_json::Error,
) -> Result<(), AcpError> {
    let err = RpcError::parse_error(e.to_string());
    let resp = Response::err(Id::Number(0), err);
    write_jsonrpc(stdout, format, &resp).await
}

/// 写 JSON-RPC 错误响应。
async fn write_error_response(
    stdout: &SharedStdout,
    format: WireFormat,
    id: Id,
    error: RpcError,
) -> Result<(), AcpError> {
    let resp = Response::err(id, error);
    write_jsonrpc(stdout, format, &resp).await
}

/// 写 JSON-RPC 成功响应。
async fn write_ok_response(
    stdout: &SharedStdout,
    format: WireFormat,
    id: Id,
    result: serde_json::Value,
) -> Result<(), AcpError> {
    let resp = Response::ok(id, result);
    write_jsonrpc(stdout, format, &resp).await
}

/// 分派 JSON-RPC 消息（兼容既有测试入口，默认 `ContentLength` 帧）。
#[cfg(test)]
async fn dispatch_message(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
    msg_rx: &mut tokio::sync::mpsc::Receiver<serde_json::Value>,
    turn_gate: std::sync::Arc<tokio::sync::Mutex<()>>,
    msg: &serde_json::Value,
) -> Result<(), AcpError> {
    dispatch_message_with_wire(
        mgr,
        stdout,
        WireFormat::ContentLength,
        msg_rx,
        turn_gate,
        msg,
    )
    .await
}

/// 分派 JSON-RPC 消息（Request 或 Notification，携带当前线格式）。
async fn dispatch_message_with_wire(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
    format: WireFormat,
    msg_rx: &mut tokio::sync::mpsc::Receiver<serde_json::Value>,
    turn_gate: std::sync::Arc<tokio::sync::Mutex<()>>,
    msg: &serde_json::Value,
) -> Result<(), AcpError> {
    let has_id = msg.get("id").is_some();
    let method = msg
        .get("method")
        .and_then(|v| v.as_str())
        .ok_or_else(|| AcpError::Frame("missing `method` field".to_string()))?;
    let params = msg
        .get("params")
        .cloned()
        .unwrap_or(serde_json::Value::Null);

    if has_id {
        let id = parse_id(msg.get("id"))?;
        if let Err(e) = dispatch_request(
            mgr.clone(),
            stdout,
            format,
            msg_rx,
            turn_gate.clone(),
            method,
            id.clone(),
            params,
        )
        .await
        {
            if matches!(e, AcpError::Shutdown) {
                return Err(e);
            }
            // 所有带 `id` 的非 IO/Shutdown 请求错误均须回写 JSON-RPC Error Response，
            // 避免编辑器客户端（Zed / JetBrains）永久等待悬空请求。
            if !matches!(e, AcpError::Io(_)) {
                let rpc_err = match &e {
                    AcpError::Protocol(_) | AcpError::Json(_) | AcpError::Frame(_) => {
                        RpcError::new(-32602, e.to_string())
                    }
                    AcpError::Session(_) => RpcError::internal(e.to_string()),
                    AcpError::Io(_) | AcpError::Shutdown => unreachable!(),
                };
                let _ = write_error_response(stdout, format, id, rpc_err).await;
            }
            tracing::warn!(method = %method, error = %e, "request handler errored");
        }
    } else {
        dispatch_notification(&mgr, stdout, method, params).await;
    }
    Ok(())
}

/// 解析 JSON-RPC `id`（Number 或 String）。
fn parse_id(id: Option<&serde_json::Value>) -> Result<Id, AcpError> {
    match id {
        Some(serde_json::Value::Number(n)) => {
            let n = n
                .as_u64()
                .ok_or_else(|| AcpError::Frame("id must be u64".to_string()))?;
            Ok(Id::Number(n))
        }
        Some(serde_json::Value::String(s)) => Ok(Id::String(s.clone())),
        None => Err(AcpError::Frame("missing id field".to_string())),
        _ => Err(AcpError::Frame("id must be number or string".to_string())),
    }
}

/// 分派 JSON-RPC Request（有 id，需响应）。
#[allow(clippy::too_many_arguments)]
async fn dispatch_request(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
    format: WireFormat,
    msg_rx: &mut tokio::sync::mpsc::Receiver<serde_json::Value>,
    turn_gate: std::sync::Arc<tokio::sync::Mutex<()>>,
    method: &str,
    id: Id,
    params: serde_json::Value,
) -> Result<(), AcpError> {
    match method {
        "initialize" => handle_initialize_with_wire(stdout, format, id).await,
        "newConversation" | "session/new" => {
            handle_new_conversation(mgr, stdout, format, id, params).await
        }
        "loadConversation" | "session/load" => {
            handle_load_conversation(mgr, stdout, format, id, params).await
        }
        "session/list" => handle_list_sessions(mgr, stdout, format, id).await,
        "session/close" => handle_close_session(mgr, stdout, format, id, params).await,
        "session/delete" => handle_delete_session(mgr, stdout, format, id, params).await,
        "prompt" | "session/prompt" => {
            let _gate = turn_gate.lock().await;
            handle_prompt(mgr, stdout, format, msg_rx, id, params).await
        }
        "session/set_mode" => handle_set_mode(mgr, stdout, format, id, params).await,
        "shutdown" => {
            write_ok_response(stdout, format, id, serde_json::json!({})).await?;
            Err(AcpError::Shutdown)
        }
        "resolvePermission" | "session/resolve_permission" => {
            handle_resolve_permission(mgr, stdout, format, id, params).await
        }
        other => {
            write_error_response(
                stdout,
                format,
                id,
                RpcError::method_not_found(format!("unknown method `{other}`")),
            )
            .await
        }
    }
}

/// 分派 JSON-RPC Notification（无 id，不需响应）。
async fn dispatch_notification(
    mgr: &Arc<SessionManager>,
    _stdout: &SharedStdout,
    method: &str,
    params: serde_json::Value,
) {
    match method {
        "cancel" | "session/cancel" => {
            let p: CancelParams = serde_json::from_value(params).unwrap_or(CancelParams {
                conversation_id: String::new(),
            });
            if let Err(e) = mgr.cancel(&p.conversation_id).await {
                tracing::warn!(
                    conversation_id = %p.conversation_id,
                    error = %e,
                    "ACP cancel failed"
                );
            }
        }
        "initialized" => {
            // ACP `initialized` 通知（类似 LSP）：客户端确认 initialize 完成，no-op
            tracing::debug!("ACP client sent `initialized` notification");
        }
        other => {
            // 未知通知：按 JSON-RPC 规范静默忽略（不响应）
            tracing::debug!(method = %other, "ignoring unknown ACP notification");
        }
    }
}

/// `initialize` 处理（测试兼容入口，默认 `ContentLength` 帧）。
#[cfg(test)]
async fn handle_initialize(stdout: &SharedStdout, id: Id) -> Result<(), AcpError> {
    handle_initialize_with_wire(stdout, WireFormat::ContentLength, id).await
}

/// `initialize` 处理：同时返回标准 ACP v1 握手字段（`protocolVersion`/`agentInfo`/`agentCapabilities`）
/// 与既有兼容字段（`name`/`version`/`capabilities`）。
async fn handle_initialize_with_wire(
    stdout: &SharedStdout,
    format: WireFormat,
    id: Id,
) -> Result<(), AcpError> {
    let info = AgentInfo {
        name: "minicoding".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        capabilities: AgentCapabilities {
            streaming: true,
            permissions: true,
            load_conversation: true,
        },
    };
    write_ok_response(
        stdout,
        format,
        id,
        serde_json::json!({
            "protocolVersion": 1,
            "agentInfo": {
                "name": info.name,
                "version": info.version,
            },
            "agentCapabilities": {
                "loadSession": true,
                "sessionCapabilities": {
                    "list": {},
                    "close": {},
                    "delete": {},
                },
                "promptCapabilities": {
                    "image": true,
                    "embeddedContext": true,
                },
            },
            "name": info.name,
            "version": info.version,
            "capabilities": info.capabilities,
        }),
    )
    .await
}

/// `newConversation` 处理：构造 `ServerRuntimeParams` 并创建会话。
async fn handle_new_conversation(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
    format: WireFormat,
    id: Id,
    params: serde_json::Value,
) -> Result<(), AcpError> {
    let p: NewConversationParams = if params.is_null() {
        NewConversationParams::default()
    } else {
        serde_json::from_value(params)?
    };
    let default = mgr.default_params().clone();
    let raw_workdir = p
        .workdir
        .map_or_else(|| default.workdir.clone(), camino::Utf8PathBuf::from);
    let workdir = if raw_workdir.as_str().trim().is_empty() {
        default.workdir.clone()
    } else {
        let canonical = tokio::fs::canonicalize(raw_workdir.as_std_path())
            .await
            .map_err(|e| {
                AcpError::Protocol(format!("工作目录不存在或不可访问：{raw_workdir}（{e}）"))
            })?;
        camino::Utf8PathBuf::from_path_buf(canonical)
            .map_err(|_| AcpError::Protocol(format!("工作目录非 UTF-8：{raw_workdir}")))?
    };
    //   C-22 二次确认补口——ACP（stdio）此前无 confirm_danger
    // 门控，per-session 可直建 bypass_permissions 会话（HTTP 侧已修）。
    if p.permission_mode == Some(minicoding_core::policy::PermissionMode::BypassPermissions)
        && p.confirm_danger != Some(true)
    {
        return Err(AcpError::Protocol(
            "permission_mode `bypass_permissions` 属高危配置（C-22）：全部副作用免弹窗 \
             自动放行。请在客户端确认红色警告后携带 \"confirm_danger\": true 重试"
                .to_string(),
        ));
    }
    let params = ServerRuntimeParams {
        provider_kind: p.provider.unwrap_or(default.provider_kind),
        provider_name: default.provider_name,
        api_base: default.api_base,
        api_key: default.api_key,
        model: p.model.unwrap_or(default.model),
        workdir: workdir.clone(),
        system: p.system.or(default.system),
        permission_mode: p.permission_mode.unwrap_or(default.permission_mode),
        // 自定义 workdir 需同步 OS 沙箱策略
        sandbox_policy: default.sandbox_policy.with_workdir(&workdir),
        timeout_sec: default.timeout_sec,
        max_retries: default.max_retries,
        small_model: default.small_model,
        turn_timeout_sec: default.turn_timeout_sec,
        compress: default.compress,
    };
    match mgr.create_session(Some(params)) {
        Ok(session) => {
            let session_id = session.session_id().clone();
            write_ok_response(
                stdout,
                format,
                id,
                serde_json::json!({
                    "sessionId": session_id,
                    "conversation_id": session_id,
                }),
            )
            .await
        }
        Err(e) => write_error_response(stdout, format, id, RpcError::internal(e.to_string())).await,
    }
}

/// 标准 ACP v1 `session/list`：异步返回全部已知会话摘要列表（避免在 Tokio worker 线程上阻塞 SQLite）。
async fn handle_list_sessions(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
    format: WireFormat,
    id: Id,
) -> Result<(), AcpError> {
    let sessions: Vec<serde_json::Value> = mgr
        .list_sessions_async()
        .await
        .into_iter()
        .map(|meta| {
            serde_json::json!({
                "sessionId": meta.id,
                "title": meta.summary,
                "messageCount": meta.message_count,
                "updatedAt": meta.last_message_at.to_string(),
            })
        })
        .collect();
    write_ok_response(
        stdout,
        format,
        id,
        serde_json::json!({ "sessions": sessions }),
    )
    .await
}

/// 标准 ACP v1 `session/close`：释放活跃内存会话句柄（保留持久化存储）。
async fn handle_close_session(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
    format: WireFormat,
    id: Id,
    params: serde_json::Value,
) -> Result<(), AcpError> {
    #[derive(Debug, serde::Deserialize)]
    struct CloseParams {
        #[serde(alias = "sessionId", alias = "session_id")]
        conversation_id: String,
    }
    let p: CloseParams = serde_json::from_value(params)?;
    let closed = mgr.delete(&p.conversation_id);
    write_ok_response(stdout, format, id, serde_json::json!({ "closed": closed })).await
}

/// 标准 ACP v1 `session/delete`：原子删除内存与 SQLite 主库中的会话。
async fn handle_delete_session(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
    format: WireFormat,
    id: Id,
    params: serde_json::Value,
) -> Result<(), AcpError> {
    #[derive(Debug, serde::Deserialize)]
    struct DeleteParams {
        #[serde(alias = "sessionId", alias = "session_id")]
        conversation_id: String,
    }
    let p: DeleteParams = serde_json::from_value(params)?;
    let deleted = mgr.delete_persistent(&p.conversation_id).await;
    write_ok_response(
        stdout,
        format,
        id,
        serde_json::json!({ "deleted": deleted }),
    )
    .await
}

/// `loadConversation` / `session/load` 处理：校验 session 存在，返回元信息。
async fn handle_load_conversation(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
    format: WireFormat,
    id: Id,
    params: serde_json::Value,
) -> Result<(), AcpError> {
    #[derive(Debug, serde::Deserialize)]
    struct LoadParams {
        #[serde(alias = "sessionId", alias = "session_id")]
        conversation_id: String,
    }
    let p: LoadParams = serde_json::from_value(params)?;
    match mgr.get_or_load(&p.conversation_id).await {
        Ok(session) => {
            // 标准 ACP v1 `session/load`：返回响应前按顺序回放历史消息（user_message_chunk / agent_message_chunk），
            // 供 Zed / JetBrains 在重载会话时完整恢复聊天视图（旧 ContentLength 兼容模式保持原行为）。
            if format == WireFormat::Ndjson {
                let snap = session.runtime.context().snapshot().await;
                for msg in &snap.messages {
                    let text = msg.text();
                    if text.trim().is_empty() {
                        continue;
                    }
                    let update_kind = match msg.role {
                        minicoding_core::model::Role::User => "user_message_chunk",
                        minicoding_core::model::Role::Assistant => "agent_message_chunk",
                        minicoding_core::model::Role::System
                        | minicoding_core::model::Role::Tool => continue,
                    };
                    let notif = serde_json::json!({
                        "jsonrpc": Version,
                        "method": "session/update",
                        "params": {
                            "sessionId": p.conversation_id,
                            "update": {
                                "sessionUpdate": update_kind,
                                "content": { "type": "text", "text": text },
                            }
                        }
                    });
                    write_jsonrpc(stdout, format, &notif).await?;
                }
            }
            write_ok_response(
                stdout,
                format,
                id,
                serde_json::json!({
                    "sessionId": p.conversation_id,
                    "conversation_id": p.conversation_id,
                }),
            )
            .await
        }
        Err(_) => {
            write_error_response(
                stdout,
                format,
                id,
                RpcError::new(
                    -32602,
                    format!("conversation {} not found", p.conversation_id),
                ),
            )
            .await
        }
    }
}

/// 标准 ACP v1 `session/set_mode` 处理：运行时切换会话权限模式（保留 C-22 确认门控）。
async fn handle_set_mode(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
    format: WireFormat,
    id: Id,
    params: serde_json::Value,
) -> Result<(), AcpError> {
    let p: SetModeParams = serde_json::from_value(params)?;
    if p.mode == minicoding_core::policy::PermissionMode::BypassPermissions
        && p.confirm_danger != Some(true)
    {
        return Err(AcpError::Protocol(
            "bypass_permissions requires confirm_danger: true (C-22)".to_string(),
        ));
    }
    let Ok(session) = mgr.get_or_load(&p.conversation_id).await else {
        return write_error_response(
            stdout,
            format,
            id,
            RpcError::new(
                -32602,
                format!("conversation {} not found", p.conversation_id),
            ),
        )
        .await;
    };
    if let Err(e) = session.actor.set_permission_mode(p.mode).await {
        return write_error_response(stdout, format, id, RpcError::internal(e.to_string())).await;
    }
    write_ok_response(
        stdout,
        format,
        id,
        serde_json::json!({
            "sessionId": p.conversation_id,
            "modeId": p.mode,
        }),
    )
    .await
}

/// `prompt` 处理：后台 task 执行 turn，主循环转发事件为 `session/update` 通知或双向 `session/request_permission` 请求。
#[allow(clippy::too_many_lines)]
async fn handle_prompt(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
    format: WireFormat,
    msg_rx: &mut tokio::sync::mpsc::Receiver<serde_json::Value>,
    id: Id,
    params: serde_json::Value,
) -> Result<(), AcpError> {
    let p: PromptParams = serde_json::from_value(params)?;
    let conv_id = p.conversation_id.clone();
    let user_input = p.into_user_input()?;
    let Ok(session) = mgr.get_or_load(&conv_id).await else {
        write_error_response(
            stdout,
            format,
            id,
            RpcError::new(-32602, format!("conversation {conv_id} not found")),
        )
        .await?;
        return Ok(());
    };

    let mut rx = session.subscribe_sequenced();
    let mgr_clone = mgr.clone();
    let sid_clone = conv_id.clone();
    let mut turn_task = tokio::spawn(async move {
        SessionManager::send_user_input_boxed(mgr_clone, sid_clone, user_input).await
    });

    // 双向 ACP v1 权限请求映射：`jsonrpc_req_id -> (session_id, permission_id)`
    let mut pending_acp_perms: HashMap<u64, (String, String)> = HashMap::new();
    loop {
        tokio::select! {
            biased;
            turn_result = &mut turn_task => {
                let tail = crate::server::turn_tail::drain_turn_tail(
                    &mut rx,
                    std::time::Duration::from_millis(500),
                )
                .await;
                for (seq, kind) in tail {
                    forward_event_as_update(
                        stdout,
                        format,
                        &conv_id,
                        seq,
                        &kind,
                        &session.pending_permissions,
                        &mut pending_acp_perms,
                    )
                    .await?;
                }
                match turn_result {
                    Ok(Ok(TurnOutcome::Finished(_))) => {
                        write_ok_response(stdout, format, id, serde_json::json!({
                            "sessionId": conv_id,
                            "conversation_id": conv_id,
                            "stopReason": "end_turn",
                            "status": "completed",
                        })).await?;
                    }
                    Ok(Ok(TurnOutcome::Interrupted(_))) => {
                        write_ok_response(stdout, format, id, serde_json::json!({
                            "sessionId": conv_id,
                            "conversation_id": conv_id,
                            "stopReason": "cancelled",
                            "status": "completed",
                        })).await?;
                    }
                    Ok(Ok(TurnOutcome::Failed(e))) => {
                        write_error_response(stdout, format, id, RpcError::internal(format!("turn failed: {e}"))).await?;
                    }
                    Ok(Err(e)) => {
                        write_error_response(stdout, format, id, RpcError::internal(format!("turn error: {e}"))).await?;
                    }
                    Err(e) => {
                        write_error_response(stdout, format, id, RpcError::internal(format!("turn task panicked: {e}"))).await?;
                    }
                }
                break;
            }
            event_result = rx.recv() => {
                match event_result {
                    Ok((seq, kind)) => {
                        forward_event_as_update(
                            stdout,
                            format,
                            &conv_id,
                            seq,
                            &kind,
                            &session.pending_permissions,
                            &mut pending_acp_perms,
                        )
                        .await?;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        tracing::warn!(conversation_id = %conv_id, "ACP event consumer lagged");
                        let notif = Notification {
                            jsonrpc: Version,
                            method: "session/update".to_string(),
                            params: Some(serde_json::json!({
                                "sessionId": conv_id,
                                "conversation_id": conv_id,
                                "update": {
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": {
                                        "type": "text",
                                        "text": "event stream lagged: some events were dropped; reload the conversation to re-sync",
                                    },
                                    "type": "agent_message",
                                    "text": "event stream lagged: some events were dropped; reload the conversation to re-sync",
                                },
                            })),
                        };
                        let _ = write_jsonrpc(stdout, format, &notif).await;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            next_msg = msg_rx.recv() => {
                if let Some(m) = next_msg {
                    handle_turn_message(mgr.clone(), stdout, format, &mut pending_acp_perms, m).await?;
                } else {
                    tracing::info!(conversation_id = %conv_id, "ACP stdin EOF during turn");
                    let _ = mgr.cancel(&conv_id).await;
                    break;
                }
            }
        }
    }
    Ok(())
}

/// turn 期间收到的消息处理：
/// 1. 客户端对 `session/request_permission` 的 JSON-RPC Response（含 `id` + `result`/`error`，无 `method`）；
/// 2. 兼容旧版 `resolvePermission` 请求；
/// 3. `cancel` / `session/cancel` 通知中断 turn；
/// 4. 其余请求回 `method_not_found`。
async fn handle_turn_message(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
    format: WireFormat,
    pending_acp_perms: &mut HashMap<u64, (String, String)>,
    m: serde_json::Value,
) -> Result<(), AcpError> {
    // 1. 标准 ACP v1：Client 对 Agent 发出的 `session/request_permission` 的 JSON-RPC Response
    if m.get("method").is_none()
        && let Some(resp_id) = m.get("id").and_then(serde_json::Value::as_u64)
        && let Some((sid, pid)) = pending_acp_perms.remove(&resp_id)
    {
        let decision = parse_acp_permission_outcome(&m);
        if let Err(e) = mgr.resolve_permission(&sid, &pid, decision).await {
            tracing::warn!(session = %sid, permission_id = %pid, error = %e, "ACP permission response resolve failed");
        }
        return Ok(());
    }

    let method = m.get("method").and_then(|v| v.as_str()).unwrap_or("");
    match method {
        "resolvePermission" | "session/resolve_permission" => {
            if m.get("id").is_some() {
                let rid = parse_id(m.get("id"))?;
                let params = m.get("params").cloned().unwrap_or(serde_json::Value::Null);
                if let Err(e) =
                    handle_resolve_permission(mgr.clone(), stdout, format, rid, params).await
                {
                    tracing::warn!(error = %e, "ACP resolvePermission failed");
                }
            }
        }
        "cancel" | "session/cancel" => {
            let p: CancelParams =
                serde_json::from_value(m.get("params").cloned().unwrap_or(serde_json::Value::Null))
                    .unwrap_or(CancelParams {
                        conversation_id: String::new(),
                    });
            if let Err(e) = mgr.cancel(&p.conversation_id).await {
                tracing::warn!(
                    conversation_id = %p.conversation_id,
                    error = %e,
                    "ACP cancel failed"
                );
            }
        }
        other => {
            if m.get("id").is_some() {
                let rid = parse_id(m.get("id"))?;
                write_error_response(
                    stdout,
                    format,
                    rid,
                    RpcError::method_not_found(format!(
                        "turn in progress, method not supported: {other}"
                    )),
                )
                .await?;
            } else {
                tracing::debug!(
                    method = %other,
                    "ignoring ACP notification during turn"
                );
            }
        }
    }
    Ok(())
}

/// `resolvePermission` 处理：转发决策到 `SessionManager`。
async fn handle_resolve_permission(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
    format: WireFormat,
    id: Id,
    params: serde_json::Value,
) -> Result<(), AcpError> {
    let p: ResolvePermissionParams = serde_json::from_value(params)?;
    match mgr
        .resolve_permission(&p.conversation_id, &p.permission_id, p.decision)
        .await
    {
        Ok(()) => {
            write_ok_response(stdout, format, id, serde_json::json!({"resolved": true})).await
        }
        Err(e) => {
            write_error_response(stdout, format, id, RpcError::new(-32602, e.to_string())).await
        }
    }
}

/// 把 `EventKind` 转发至 stdout：
/// - `WireFormat::Ndjson`（标准 ACP v1）：`PermissionRequested` 发出双向 `session/request_permission` JSON-RPC Request，其余事件映射为标准 `session/update`（含 `sessionUpdate` 判别字段）；
/// - `WireFormat::ContentLength`（旧版兼容）：保持原有 `EventDto` 透传语义。
async fn forward_event_as_update(
    stdout: &SharedStdout,
    format: WireFormat,
    conversation_id: &str,
    seq: u64,
    kind: &EventKind,
    pending_permissions: &PendingPermissions,
    pending_acp_perms: &mut HashMap<u64, (String, String)>,
) -> Result<(), AcpError> {
    if format == WireFormat::Ndjson {
        if let EventKind::PermissionRequested {
            id: perm_id,
            tool,
            summary,
            ..
        } = kind
        {
            let options: Vec<PromptOption> = {
                let guard = pending_permissions.lock().await;
                guard.get(perm_id).map_or_else(
                    || vec![PromptOption::AllowOnce, PromptOption::DenyOnce],
                    |p| p.options.clone(),
                )
            };
            let req_id = next_agent_request_id();
            pending_acp_perms.insert(req_id, (conversation_id.to_string(), perm_id.clone()));
            let req = build_acp_permission_request(
                req_id,
                conversation_id,
                perm_id,
                tool,
                summary,
                &options,
            );
            return write_jsonrpc(stdout, format, &req).await;
        }
        if let Some(notif) = build_acp_v1_session_update(conversation_id, seq, kind) {
            return write_jsonrpc(stdout, format, &notif).await;
        }
        return Ok(());
    }

    let notif = build_legacy_session_update(conversation_id, seq, kind);
    write_jsonrpc(stdout, format, &notif).await
}

#[cfg(test)]
#[path = "acp_tests.rs"]
mod tests;
