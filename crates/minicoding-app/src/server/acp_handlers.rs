//! 标准 ACP v1 会话生命周期与握手 RPC 处理器（自 `server/acp.rs` 拆分）。
//!
//! 覆盖方法：`initialize`、`session/new`、`session/load`、`session/list`、
//! `session/close`、`session/delete`、`session/set_mode`。

use super::wire::{
    NewSessionParams, SetModeParams, build_acp_session_info_update, build_acp_usage_update,
    parse_client_capabilities,
};
use super::{
    AcpError, SharedClientCaps, SharedStdout, write_error_response, write_jsonrpc,
    write_ok_response,
};
use crate::server::runtime_builder::ServerRuntimeParams;
use crate::server::session_mgr::SessionManager;
use minicoding_protocol::jsonrpc::{Error as RpcError, Id, Version};
use std::sync::Arc;

/// 标准 ACP v1 `initialize`：协商并保存客户端 `clientCapabilities`（含 `elicitation.form`/`url`），
/// 返回 `protocolVersion`、`agentInfo` 与 `agentCapabilities`。
pub(super) async fn handle_initialize(
    stdout: &SharedStdout,
    id: Id,
    params: &serde_json::Value,
    client_caps: &SharedClientCaps,
) -> Result<(), AcpError> {
    let parsed_caps = parse_client_capabilities(params);
    *client_caps
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = parsed_caps;
    write_ok_response(
        stdout,
        id,
        serde_json::json!({
            "protocolVersion": 1,
            "agentInfo": {
                "name": "minicoding",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "agentCapabilities": {
                "loadSession": true,
                "sessionCapabilities": {
                    "list": {},
                    "close": {},
                    "delete": {},
                    "title": {},
                },
                "promptCapabilities": {
                    "image": true,
                    "embeddedContext": true,
                },
            },
        }),
    )
    .await
}

/// 标准 ACP v1 `session/new`：校验工作目录与 C-22 二次确认门控后创建会话。
pub(super) async fn handle_new_session(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
    id: Id,
    params: serde_json::Value,
) -> Result<(), AcpError> {
    let p: NewSessionParams = if params.is_null() {
        NewSessionParams::default()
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
        let meta = tokio::fs::metadata(&canonical).await.map_err(|e| {
            AcpError::Protocol(format!("无法读取工作目录元数据：{raw_workdir}（{e}）"))
        })?;
        if !meta.is_dir() {
            return Err(AcpError::Protocol(format!(
                "工作目录必须是目录而非文件：{raw_workdir}"
            )));
        }
        camino::Utf8PathBuf::from_path_buf(canonical)
            .map_err(|_| AcpError::Protocol(format!("工作目录非 UTF-8：{raw_workdir}")))?
    };
    if p.permission_mode == Some(minicoding_core::policy::PermissionMode::BypassPermissions)
        && p.confirm_danger != Some(true)
    {
        return Err(AcpError::Protocol(
            "permission_mode `bypass_permissions` 属高危配置（C-22）：全部副作用免弹窗 \
             自动放行。请在客户端确认红色警告后携带 \"confirm_danger\": true 重试"
                .to_string(),
        ));
    }
    let runtime_params = ServerRuntimeParams {
        provider_kind: p.provider.unwrap_or(default.provider_kind),
        provider_name: default.provider_name,
        api_base: default.api_base,
        api_key: default.api_key,
        model: p.model.unwrap_or(default.model),
        workdir: workdir.clone(),
        system: p.system.or(default.system),
        permission_mode: p.permission_mode.unwrap_or(default.permission_mode),
        sandbox_policy: default.sandbox_policy.with_workdir(&workdir),
        timeout_sec: default.timeout_sec,
        max_retries: default.max_retries,
        small_model: default.small_model,
        turn_timeout_sec: default.turn_timeout_sec,
        compress: default.compress,
    };
    match mgr.create_session(Some(runtime_params)) {
        Ok(session) => {
            let session_id = session.session_id().clone();
            write_ok_response(
                stdout,
                id,
                serde_json::json!({
                    "sessionId": session_id,
                }),
            )
            .await
        }
        Err(e) => write_error_response(stdout, id, RpcError::internal(e.to_string())).await,
    }
}

/// 标准 ACP v1 `session/list`：异步返回全部已知会话摘要列表（不阻塞 Tokio worker）。
pub(super) async fn handle_list_sessions(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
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
    write_ok_response(stdout, id, serde_json::json!({ "sessions": sessions })).await
}

/// 标准 ACP v1 `session/close`：释放活跃内存会话句柄（保留持久化存储）。
pub(super) async fn handle_close_session(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
    id: Id,
    params: serde_json::Value,
) -> Result<(), AcpError> {
    #[derive(Debug, serde::Deserialize)]
    struct CloseParams {
        #[serde(alias = "session_id")]
        #[serde(rename = "sessionId")]
        session_id: String,
    }
    let p: CloseParams = serde_json::from_value(params)?;
    let closed = mgr.delete(&p.session_id);
    write_ok_response(stdout, id, serde_json::json!({ "closed": closed })).await
}

/// 标准 ACP v1 `session/delete`：原子删除内存与 SQLite 主库中的会话。
pub(super) async fn handle_delete_session(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
    id: Id,
    params: serde_json::Value,
) -> Result<(), AcpError> {
    #[derive(Debug, serde::Deserialize)]
    struct DeleteParams {
        #[serde(alias = "session_id")]
        #[serde(rename = "sessionId")]
        session_id: String,
    }
    let p: DeleteParams = serde_json::from_value(params)?;
    let _ = mgr.cancel_if_loaded(&p.session_id);
    let deleted = mgr.delete_persistent(&p.session_id).await;
    write_ok_response(stdout, id, serde_json::json!({ "deleted": deleted })).await
}

/// 标准 ACP v1 `session/load`：加载会话并在返回响应前按序回放历史消息块。
pub(super) async fn handle_load_session(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
    id: Id,
    params: serde_json::Value,
) -> Result<(), AcpError> {
    #[derive(Debug, serde::Deserialize)]
    struct LoadParams {
        #[serde(alias = "session_id")]
        #[serde(rename = "sessionId")]
        session_id: String,
    }
    let p: LoadParams = serde_json::from_value(params)?;
    match mgr.get_or_load(&p.session_id).await {
        Ok(session) => {
            let snap = session.runtime.context().snapshot().await;
            for msg in &snap.messages {
                let text = msg.text();
                if text.trim().is_empty() {
                    continue;
                }
                let update_kind = match msg.role {
                    minicoding_core::model::Role::User => "user_message_chunk",
                    minicoding_core::model::Role::Assistant => "agent_message_chunk",
                    minicoding_core::model::Role::System | minicoding_core::model::Role::Tool => {
                        continue;
                    }
                };
                let notif = serde_json::json!({
                    "jsonrpc": Version,
                    "method": "session/update",
                    "params": {
                        "sessionId": p.session_id,
                        "update": {
                            "sessionUpdate": update_kind,
                            "content": { "type": "text", "text": text },
                        }
                    }
                });
                write_jsonrpc(stdout, &notif).await?;
            }
            let breakdown = session.runtime.context_breakdown().await;
            let cost = session.runtime.cost_stats();
            if let Some(usage_notif) = build_acp_usage_update(
                &p.session_id,
                breakdown.used_tokens(),
                breakdown.context_window,
                cost.total_cost_usd,
            ) {
                write_jsonrpc(stdout, &usage_notif).await?;
            }
            write_ok_response(
                stdout,
                id,
                serde_json::json!({
                    "sessionId": p.session_id,
                }),
            )
            .await
        }
        Err(_) => {
            write_error_response(
                stdout,
                id,
                RpcError::new(-32602, format!("session {} not found", p.session_id)),
            )
            .await
        }
    }
}

/// 标准 ACP v1 `session/set_mode`：运行时切换会话权限模式（保留 C-22 确认门控）。
pub(super) async fn handle_set_mode(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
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
    let Ok(session) = mgr.get_or_load(&p.session_id).await else {
        return write_error_response(
            stdout,
            id,
            RpcError::new(-32602, format!("session {} not found", p.session_id)),
        )
        .await;
    };
    if let Err(e) = session.actor.set_permission_mode(p.mode).await {
        return write_error_response(stdout, id, RpcError::internal(e.to_string())).await;
    }
    write_ok_response(
        stdout,
        id,
        serde_json::json!({
            "sessionId": p.session_id,
            "modeId": p.mode,
        }),
    )
    .await
}

/// 标准 ACP `session/set_title`（2026-12 稳定规范）：无需先加载会话，也允许在 turn 执行期间调用。
///
/// 规范化标题（剥离控制字符、折叠空白并截断至 120 字符）；归一化后为空返回 `-32602`。
pub(super) async fn handle_set_title(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
    id: Id,
    params: serde_json::Value,
) -> Result<(), AcpError> {
    #[derive(Debug, serde::Deserialize)]
    struct SetTitleParams {
        #[serde(alias = "session_id")]
        #[serde(rename = "sessionId")]
        session_id: String,
        title: String,
    }
    const MAX_TITLE_CHARS: usize = 120;
    let p: SetTitleParams = serde_json::from_value(params)?;
    let normalized: String = p
        .title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_TITLE_CHARS)
        .collect();
    if normalized.is_empty() {
        return write_error_response(
            stdout,
            id,
            RpcError::new(-32602, "Title must not be empty.".to_string()),
        )
        .await;
    }
    match mgr.set_session_title(&p.session_id, &normalized).await {
        Ok(true) => {
            let info_notif = build_acp_session_info_update(&p.session_id, &normalized);
            write_jsonrpc(stdout, &info_notif).await?;
            write_ok_response(
                stdout,
                id,
                serde_json::json!({
                    "title": normalized,
                }),
            )
            .await
        }
        Ok(false) => {
            write_error_response(
                stdout,
                id,
                RpcError::new(-32602, format!("session {} not found", p.session_id)),
            )
            .await
        }
        Err(e) => write_error_response(stdout, id, RpcError::internal(e.to_string())).await,
    }
}
