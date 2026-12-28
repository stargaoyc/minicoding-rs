//! 纯标准 ACP v1 NDJSON stdio 适配器：支持 Zed / `JetBrains` 等编辑器原生嵌入。
//!
//! 严格采用标准 ACP v1 NDJSON 传输帧（每行一条 JSON-RPC 2.0 消息），支持
//! `initialize`、`session/new`、`session/load`、`session/list`、`session/close`、
//! `session/delete`、`session/prompt`、`session/set_mode`、`session/cancel`
//! 与双向 `session/request_permission`。

use crate::server::prompter::PendingPermissions;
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

#[path = "acp_handlers.rs"]
mod handlers;
#[path = "acp_wire.rs"]
mod wire;

use handlers::{
    handle_close_session, handle_delete_session, handle_initialize, handle_list_sessions,
    handle_load_session, handle_new_session, handle_set_mode, handle_set_title,
};
use wire::{
    AcpClientCapabilities, CancelParams, PromptParams, build_acp_elicitation_request,
    build_acp_permission_request, build_acp_url_elicitation_request, build_acp_usage_update,
    build_acp_v1_session_update, elicitation_outcome_to_decision, next_agent_request_id,
    parse_acp_elicitation_response, parse_acp_permission_outcome, read_ndjson_message,
    ui_ask_form_schema, write_ndjson_line,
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
    /// 客户端发送了非法 NDJSON 帧或超长行。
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
pub(super) type SharedStdout = Arc<Mutex<Box<dyn AsyncWrite + Send + Unpin>>>;
/// 绑定到当前 ACP 连接的客户端能力快照（经 `initialize` 协商更新）。
type SharedClientCaps = Arc<std::sync::Mutex<AcpClientCapabilities>>;

/// Agent → Client 在途双向请求类型（权限审批或 `ui.ask` Elicitation）。
#[derive(Debug, Clone)]
enum PendingAcpRequest {
    Permission { session_id: String, perm_id: String },
    Elicitation { session_id: String, perm_id: String },
}

/// RAII 守卫：ACP stdio 服务无论以 `shutdown`、EOF 还是错误退出，均调用 `SessionManager::shutdown_all` 回收所有活跃 Actor。
struct AcpShutdownGuard(Arc<SessionManager>);

impl Drop for AcpShutdownGuard {
    fn drop(&mut self) {
        self.0.shutdown_all();
    }
}

/// 启动标准 ACP v1 NDJSON stdio server：从 stdin 逐行读 JSON-RPC 消息，向 stdout 写出响应/通知。
///
/// # Errors
/// stdin/stdout IO 错误时返回 `AcpError`；单条请求业务错误以 JSON-RPC Error Response 回写不退出主循环。
pub async fn serve_acp(mgr: Arc<SessionManager>) -> Result<(), AcpError> {
    #[cfg(feature = "lsp-client")]
    let _lsp_guard = minicoding_tools::LspClientManager::shutdown_guard();
    let _shutdown_guard = AcpShutdownGuard(mgr.clone());

    let stdout: Box<dyn AsyncWrite + Send + Unpin> = Box::new(tokio::io::stdout());
    let stdout: SharedStdout = Arc::new(Mutex::new(stdout));
    let client_caps: SharedClientCaps =
        Arc::new(std::sync::Mutex::new(AcpClientCapabilities::default()));
    let turn_gate: Arc<Mutex<()>> = Arc::new(Mutex::new(()));

    let (msg_tx, mut msg_rx) = tokio::sync::mpsc::channel::<serde_json::Value>(16);
    let reader_stdout = stdout.clone();
    let reader_task = tokio::spawn(async move {
        let mut reader = BufReader::new(tokio::io::stdin());
        loop {
            match read_ndjson_message(&mut reader).await {
                Ok(payload) => {
                    if payload.is_empty() {
                        continue;
                    }
                    let msg: serde_json::Value = match serde_json::from_slice(&payload) {
                        Ok(v) => v,
                        Err(e) => {
                            write_parse_error(&reader_stdout, e).await?;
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
                    tracing::warn!(error = %e, "ACP read_ndjson_message failed");
                    break;
                }
            }
        }
        Ok::<(), AcpError>(())
    });

    while let Some(msg) = msg_rx.recv().await {
        if let Err(e) = dispatch_message_with_caps(
            mgr.clone(),
            &stdout,
            &client_caps,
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

    let _ = reader_task.await;
    Ok(())
}

/// 写一条标准 ACP v1 NDJSON JSON-RPC 消息。
pub(super) async fn write_jsonrpc<T: serde::Serialize>(
    stdout: &SharedStdout,
    msg: &T,
) -> Result<(), AcpError> {
    let json = serde_json::to_vec(msg)?;
    write_ndjson_line(stdout, &json).await
}

/// 写 parse error 响应（无法获取 request id）。
async fn write_parse_error(stdout: &SharedStdout, e: serde_json::Error) -> Result<(), AcpError> {
    let resp = Response::err(Id::Number(0), RpcError::parse_error(e.to_string()));
    write_jsonrpc(stdout, &resp).await
}

/// 写 JSON-RPC 错误响应。
pub(super) async fn write_error_response(
    stdout: &SharedStdout,
    id: Id,
    error: RpcError,
) -> Result<(), AcpError> {
    let resp = Response::err(id, error);
    write_jsonrpc(stdout, &resp).await
}

/// 写 JSON-RPC 成功响应。
pub(super) async fn write_ok_response(
    stdout: &SharedStdout,
    id: Id,
    result: serde_json::Value,
) -> Result<(), AcpError> {
    let resp = Response::ok(id, result);
    write_jsonrpc(stdout, &resp).await
}

/// 分派标准 ACP v1 JSON-RPC 消息（默认能力快照，供单测复用）。
#[cfg(test)]
async fn dispatch_message(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
    msg_rx: &mut tokio::sync::mpsc::Receiver<serde_json::Value>,
    turn_gate: Arc<Mutex<()>>,
    msg: &serde_json::Value,
) -> Result<(), AcpError> {
    let caps = Arc::new(std::sync::Mutex::new(AcpClientCapabilities::default()));
    dispatch_message_with_caps(mgr, stdout, &caps, msg_rx, turn_gate, msg).await
}

/// 分派标准 ACP v1 JSON-RPC 消息（携带连接级 `client_caps` 协商状态）。
async fn dispatch_message_with_caps(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
    client_caps: &SharedClientCaps,
    msg_rx: &mut tokio::sync::mpsc::Receiver<serde_json::Value>,
    turn_gate: Arc<Mutex<()>>,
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
            client_caps,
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
                let _ = write_error_response(stdout, id, rpc_err).await;
            }
            tracing::warn!(method = %method, error = %e, "request handler errored");
        }
    } else {
        dispatch_notification(&mgr, method, params);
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

/// 分派标准 ACP v1 JSON-RPC Request（有 id，需响应）。
#[allow(clippy::too_many_arguments)]
async fn dispatch_request(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
    client_caps: &SharedClientCaps,
    msg_rx: &mut tokio::sync::mpsc::Receiver<serde_json::Value>,
    turn_gate: Arc<Mutex<()>>,
    method: &str,
    id: Id,
    params: serde_json::Value,
) -> Result<(), AcpError> {
    match method {
        "initialize" => handle_initialize(stdout, id, &params, client_caps).await,
        "session/new" => handle_new_session(mgr, stdout, id, params).await,
        "session/load" => handle_load_session(mgr, stdout, id, params).await,
        "session/list" => handle_list_sessions(mgr, stdout, id).await,
        "session/close" => handle_close_session(mgr, stdout, id, params).await,
        "session/delete" => handle_delete_session(mgr, stdout, id, params).await,
        "session/prompt" => {
            let _gate = turn_gate.lock().await;
            let caps = *client_caps
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            handle_prompt(mgr, stdout, caps, msg_rx, id, params).await
        }
        "session/set_mode" => handle_set_mode(mgr, stdout, id, params).await,
        "session/set_title" => handle_set_title(mgr, stdout, id, params).await,
        "shutdown" => {
            write_ok_response(stdout, id, serde_json::json!({})).await?;
            Err(AcpError::Shutdown)
        }
        other => {
            write_error_response(
                stdout,
                id,
                RpcError::method_not_found(format!("unknown method `{other}`")),
            )
            .await
        }
    }
}

/// 分派标准 ACP v1 JSON-RPC Notification（无 id，不需响应）。
fn dispatch_notification(mgr: &Arc<SessionManager>, method: &str, params: serde_json::Value) {
    match method {
        "session/cancel" => {
            let p: CancelParams = serde_json::from_value(params).unwrap_or(CancelParams {
                session_id: String::new(),
            });
            // 仅取消已加载到内存的活跃会话，避免为取消冷会话或不存在的会话触发 Runtime 懒加载。
            if !mgr.cancel_if_loaded(&p.session_id) {
                tracing::debug!(session_id = %p.session_id, "ACP cancel skipped: session not loaded");
            }
        }
        "initialized" => {
            tracing::debug!("ACP client sent `initialized` notification");
        }
        other => {
            tracing::debug!(method = %other, "ignoring unknown ACP notification");
        }
    }
}

/// 标准 ACP v1 `session/prompt`：后台 task 执行 turn，主循环转发 `session/update`、双向 `session/request_permission` 与 `elicitation/create`。
#[allow(clippy::too_many_lines)]
async fn handle_prompt(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
    client_caps: AcpClientCapabilities,
    msg_rx: &mut tokio::sync::mpsc::Receiver<serde_json::Value>,
    id: Id,
    params: serde_json::Value,
) -> Result<(), AcpError> {
    let p: PromptParams = serde_json::from_value(params)?;
    let session_id = p.session_id.clone();
    let user_input = p.into_user_input()?;
    let Ok(session) = mgr.get_or_load(&session_id).await else {
        write_error_response(
            stdout,
            id,
            RpcError::new(-32602, format!("session {session_id} not found")),
        )
        .await?;
        return Ok(());
    };

    let session_workdir = session.runtime.workspace_snapshot().workdir;
    let mut rx = session.subscribe_sequenced();
    let mgr_clone = mgr.clone();
    let sid_clone = session_id.clone();
    let mut turn_task = tokio::spawn(async move {
        SessionManager::send_user_input_boxed(mgr_clone, sid_clone, user_input).await
    });

    let mut pending_acp_reqs: HashMap<u64, PendingAcpRequest> = HashMap::new();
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
                        client_caps,
                        &session_id,
                        Some(session_workdir.as_path()),
                        seq,
                        &kind,
                        &session.pending_permissions,
                        &mut pending_acp_reqs,
                    )
                    .await?;
                }
                // 回合结束后推送标准 ACP `usage_update`（实时上下文占用与累计美元费用），
                // 使 Zed / JetBrains 无需轮询即可刷新上下文进度条与花费。
                let breakdown = session.runtime.context_breakdown().await;
                let cost = session.runtime.cost_stats();
                if let Some(usage_notif) = build_acp_usage_update(
                    &session_id,
                    breakdown.used_tokens(),
                    breakdown.context_window,
                    cost.total_cost_usd,
                ) {
                    let _ = write_jsonrpc(stdout, &usage_notif).await;
                }
                match turn_result {
                    Ok(Ok(TurnOutcome::Finished(_))) => {
                        write_ok_response(stdout, id, serde_json::json!({
                            "sessionId": session_id,
                            "stopReason": "end_turn",
                        })).await?;
                    }
                    Ok(Ok(TurnOutcome::Interrupted(_))) => {
                        write_ok_response(stdout, id, serde_json::json!({
                            "sessionId": session_id,
                            "stopReason": "cancelled",
                        })).await?;
                    }
                    Ok(Ok(TurnOutcome::Failed(e))) => {
                        write_error_response(stdout, id, RpcError::internal(format!("turn failed: {e}"))).await?;
                    }
                    Ok(Err(e)) => {
                        write_error_response(stdout, id, RpcError::internal(format!("turn error: {e}"))).await?;
                    }
                    Err(e) => {
                        write_error_response(stdout, id, RpcError::internal(format!("turn task panicked: {e}"))).await?;
                    }
                }
                break;
            }
            event_result = rx.recv() => {
                match event_result {
                    Ok((seq, kind)) => {
                        forward_event_as_update(
                            stdout,
                            client_caps,
                            &session_id,
                            Some(session_workdir.as_path()),
                            seq,
                            &kind,
                            &session.pending_permissions,
                            &mut pending_acp_reqs,
                        )
                        .await?;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        tracing::warn!(session_id = %session_id, "ACP event consumer lagged");
                        let notif = Notification {
                            jsonrpc: Version,
                            method: "session/update".to_string(),
                            params: Some(serde_json::json!({
                                "sessionId": session_id,
                                "update": {
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": {
                                        "type": "text",
                                        "text": "event stream lagged: some events were dropped; reload the session to re-sync",
                                    },
                                },
                            })),
                        };
                        let _ = write_jsonrpc(stdout, &notif).await;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            next_msg = msg_rx.recv() => {
                if let Some(m) = next_msg {
                    handle_turn_message(mgr.clone(), stdout, &mut pending_acp_reqs, m).await?;
                } else {
                    tracing::info!(session_id = %session_id, "ACP stdin EOF during turn");
                    let _ = mgr.cancel_if_loaded(&session_id);
                    break;
                }
            }
        }
    }
    Ok(())
}

/// turn 期间收到的消息处理：双向 `session/request_permission` / `elicitation/create` 响应与 `session/cancel` 通知。
async fn handle_turn_message(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
    pending_acp_reqs: &mut HashMap<u64, PendingAcpRequest>,
    m: serde_json::Value,
) -> Result<(), AcpError> {
    if m.get("method").is_none()
        && let Some(resp_id) = m.get("id").and_then(serde_json::Value::as_u64)
        && let Some(pending) = pending_acp_reqs.remove(&resp_id)
    {
        let (sid, pid, decision) = match pending {
            PendingAcpRequest::Permission {
                session_id,
                perm_id,
            } => (session_id, perm_id, parse_acp_permission_outcome(&m)),
            PendingAcpRequest::Elicitation {
                session_id,
                perm_id,
            } => (
                session_id,
                perm_id,
                elicitation_outcome_to_decision(parse_acp_elicitation_response(&m)),
            ),
        };
        if let Err(e) = mgr.resolve_permission(&sid, &pid, decision).await {
            tracing::warn!(session = %sid, permission_id = %pid, error = %e, "ACP bidirectional response resolve failed");
        }
        return Ok(());
    }

    let method = m.get("method").and_then(|v| v.as_str()).unwrap_or("");
    match method {
        "session/cancel" => {
            let p: CancelParams =
                serde_json::from_value(m.get("params").cloned().unwrap_or(serde_json::Value::Null))
                    .unwrap_or(CancelParams {
                        session_id: String::new(),
                    });
            if !mgr.cancel_if_loaded(&p.session_id) {
                tracing::debug!(session_id = %p.session_id, "ACP cancel skipped: session not loaded");
            }
        }
        "session/set_title" => {
            if m.get("id").is_some() {
                let rid = parse_id(m.get("id"))?;
                let params = m.get("params").cloned().unwrap_or(serde_json::Value::Null);
                handle_set_title(mgr, stdout, rid, params).await?;
            }
        }
        other => {
            if m.get("id").is_some() {
                let rid = parse_id(m.get("id"))?;
                write_error_response(
                    stdout,
                    rid,
                    RpcError::method_not_found(format!(
                        "turn in progress, method not supported: {other}"
                    )),
                )
                .await?;
            } else {
                tracing::debug!(method = %other, "ignoring ACP notification during turn");
            }
        }
    }
    Ok(())
}

/// 将内部 `EventKind` 转发为标准 ACP v1 `session/update` 通知、双向 `elicitation/create`（`ui.ask`）
/// 或双向 `session/request_permission` 请求。
#[allow(clippy::too_many_arguments)]
async fn forward_event_as_update(
    stdout: &SharedStdout,
    client_caps: AcpClientCapabilities,
    session_id: &str,
    workdir: Option<&camino::Utf8Path>,
    seq: u64,
    kind: &EventKind,
    pending_permissions: &PendingPermissions,
    pending_acp_reqs: &mut HashMap<u64, PendingAcpRequest>,
) -> Result<(), AcpError> {
    if let EventKind::PermissionRequested {
        id: perm_id,
        tool,
        summary,
        ..
    } = kind
    {
        let (options, preview): (Vec<PromptOption>, Option<String>) = {
            let guard = pending_permissions.lock().await;
            guard.get(perm_id).map_or_else(
                || (vec![PromptOption::AllowOnce, PromptOption::DenyOnce], None),
                |p| (p.options.clone(), p.preview.clone()),
            )
        };
        let req_id = next_agent_request_id();
        if tool == "ui.ask" {
            let external_url = preview
                .as_deref()
                .filter(|u| u.starts_with("https://") || u.starts_with("http://"));
            if let Some(url) = external_url {
                // ACP 规范：URL 模式绝不可降级为 form；仅当客户端显式声明 elicitation.url 时发送 URL elicitation
                if client_caps.elicitation_url {
                    pending_acp_reqs.insert(
                        req_id,
                        PendingAcpRequest::Elicitation {
                            session_id: session_id.to_string(),
                            perm_id: perm_id.clone(),
                        },
                    );
                    let req = build_acp_url_elicitation_request(
                        req_id, session_id, perm_id, summary, url,
                    );
                    return write_jsonrpc(stdout, &req).await;
                }
            } else if client_caps.elicitation_form {
                pending_acp_reqs.insert(
                    req_id,
                    PendingAcpRequest::Elicitation {
                        session_id: session_id.to_string(),
                        perm_id: perm_id.clone(),
                    },
                );
                let schema = ui_ask_form_schema();
                let req = build_acp_elicitation_request(req_id, session_id, summary, &schema);
                return write_jsonrpc(stdout, &req).await;
            }
        }
        pending_acp_reqs.insert(
            req_id,
            PendingAcpRequest::Permission {
                session_id: session_id.to_string(),
                perm_id: perm_id.clone(),
            },
        );
        let req =
            build_acp_permission_request(req_id, session_id, perm_id, tool, summary, &options);
        return write_jsonrpc(stdout, &req).await;
    }
    if let Some(notif) = build_acp_v1_session_update(session_id, seq, kind, workdir) {
        return write_jsonrpc(stdout, &notif).await;
    }
    Ok(())
}

#[cfg(test)]
#[path = "acp_tests.rs"]
mod tests;
