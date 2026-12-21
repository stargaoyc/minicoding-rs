//! ACP stdio 适配器：可被 Zed 等支持 ACP 的客户端嵌入。
//!
//! ACP（Agent Client Protocol，<https://agentclientprotocol.com>）是 JSON-RPC 2.0
//! over stdio 的协议，使用 LSP 风格 `Content-Length` 帧分隔消息。本模块实现
//! minicoding 作为 ACP agent 端：从 stdin 读 `Request`/`Notification`，向 stdout
//! 写 `Response`/`Notification`。
//!
//! ## ACP 方法映射
//!
//! | ACP 方法 | 方向 | minicoding 内部 |
//! |----------|------|----------------|
//! | `initialize` | 请求-响应 | 返回 agent 能力（无外部依赖） |
//! | `newConversation` | 请求-响应 | `SessionManager::create_session` |
//! | `loadConversation` | 请求-响应 | 校验 session 存在，返回元信息 |
//! | `prompt` | 请求-响应（流式） | `SessionManager::send_message_boxed` + `session/update` 通知 |
//! | `cancel` | 通知 | `SessionManager::cancel` |
//! | `shutdown` | 请求-响应 | 退出主循环 |
//! | `session/update` | 通知（server→client） | `EventDto` 转 `update` 增量 |
//! | `session/permissionRequest` | 通知（server→client） | `PermissionRequested` 事件转 ACP 通知 |
//! | `resolvePermission` | 请求-响应 | `SessionManager::resolve_permission` |
//!
//! ## 帧格式
//!
//! 每条消息以 ASCII header 开头，header 之间用 `\r\n` 分隔，header 与 body 之间
//! 用空行 `\r\n\r\n` 分隔：
//!
//! ```text
//! Content-Length: 1234\r\n
//! \r\n
//! { ... JSON-RPC message ... }
//! ```
//!
//! ## 安全约束
//!
//! - **C-04**：`SessionConfig` 不含 `api_key`，server 用 `default_params`；
//! - **C-05**：所有 stdout 输出是结构化 JSON-RPC，非 LLM 直接输出；
//! - **C-01**：副作用工具经 `ServerPrompter` → `session/permissionRequest` 通知 →
//!   客户端 `resolvePermission` 请求。
//!
//! 详见 `docs/dev-plan.md` 、`docs/design.md` §24。

use crate::server::runtime_builder::ServerRuntimeParams;
use crate::server::session_mgr::{SessionManager, SessionManagerError};
use minicoding_core::model::TurnOutcome;
use minicoding_core::policy::Decision;
use minicoding_protocol::event::{EventDto, EventKind};
use minicoding_protocol::jsonrpc::{Error as RpcError, Id, Notification, Response, Version};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;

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

/// ACP agent 元信息（`initialize` 响应）。
#[derive(Debug, serde::Serialize)]
struct AgentInfo {
    name: String,
    version: String,
    /// 支持的 ACP 方法集（minicoding 实现 + 扩展）。
    capabilities: AgentCapabilities,
}

/// ACP 能力声明。
#[derive(Debug, serde::Serialize)]
struct AgentCapabilities {
    /// 支持 `session/update` 流式通知。
    streaming: bool,
    /// 支持权限交互（`session/permissionRequest` + `resolvePermission`）。
    permissions: bool,
    /// 支持会话恢复（`loadConversation`）。
    load_conversation: bool,
}

/// `newConversation` 请求参数。
#[derive(Debug, serde::Deserialize, Default)]
struct NewConversationParams {
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    workdir: Option<String>,
    #[serde(default)]
    system: Option<String>,
    #[serde(default)]
    permission_mode: Option<minicoding_core::policy::PermissionMode>,
    /// C-22 二次确认：`permission_mode=BypassPermissions` 必须携带
    /// `confirm_danger: true`（与 HTTP/NDJSON 同门控）。
    #[serde(default)]
    confirm_danger: Option<bool>,
}

/// `prompt` 请求参数。
#[derive(Debug, serde::Deserialize)]
struct PromptParams {
    conversation_id: String,
    text: String,
}

/// `resolvePermission` 请求参数（minicoding 扩展）。
#[derive(Debug, serde::Deserialize)]
struct ResolvePermissionParams {
    conversation_id: String,
    permission_id: String,
    decision: Decision,
}

/// `cancel` 通知参数。
#[derive(Debug, serde::Deserialize)]
struct CancelParams {
    conversation_id: String,
}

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

    //  turn 互斥门（与 NDJSON/LSP 同款）——并发 `prompt` 若各自订阅
    // 全会话事件并转发，会双份推送 token/工具事件。串行化后单订阅者单转发。
    let turn_gate: std::sync::Arc<tokio::sync::Mutex<()>> =
        std::sync::Arc::new(tokio::sync::Mutex::new(()));

    // 读 stdin 的 task 与消息消费循环分离：`prompt` 在 turn 期间阻塞，但仍须
    // 消费后续 `resolvePermission` 请求与 `cancel` 通知，否则权限交互死锁
    // （turn 等待决策而决策消息躺在 stdin 缓冲区无人读）。
    let (msg_tx, mut msg_rx) = tokio::sync::mpsc::channel::<serde_json::Value>(16);
    let reader_stdout = stdout.clone();
    let reader_task = tokio::spawn(async move {
        let mut reader = BufReader::new(tokio::io::stdin());
        loop {
            match read_message(&mut reader).await {
                Ok(payload) => {
                    if payload.is_empty() {
                        continue;
                    }
                    // 解析为通用 JSON-RPC 消息（Request 或 Notification）
                    let msg: serde_json::Value = match serde_json::from_slice(&payload) {
                        Ok(v) => v,
                        Err(e) => {
                            write_parse_error(&reader_stdout, e).await?;
                            continue;
                        }
                    };
                    if msg_tx.send(msg).await.is_err() {
                        // 消费端已退出（stdout EOF 等），终止 reader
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
        if let Err(e) =
            dispatch_message(mgr.clone(), &stdout, &mut msg_rx, turn_gate.clone(), &msg).await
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

/// 读一条 ACP 消息（Content-Length 帧）。
async fn read_message<R>(reader: &mut BufReader<R>) -> Result<Vec<u8>, AcpError>
where
    R: AsyncReadExt + Unpin,
{
    // 1. 读 headers 直到空行
    const MAX_HEADER_LINE: usize = 64 * 1024;
    let mut content_length: Option<usize> = None;
    loop {
        let line = match crate::server::bounded_io::read_line_bounded(reader, MAX_HEADER_LINE).await
        {
            Ok(Some(Ok(l))) => l,
            Ok(Some(Err(()))) => {
                return Err(AcpError::Frame(format!(
                    "header line exceeds {MAX_HEADER_LINE} bytes"
                )));
            }
            Ok(None) => {
                return Err(AcpError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "stdin EOF while reading headers",
                )));
            }
            Err(e) => return Err(AcpError::Io(e)),
        };
        // 去除尾部 \r\n
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            // 空行：header 结束
            break;
        }
        // 解析 header（仅识别 `Content-Length: N`，忽略其他如 `Content-Type`）
        if let Some(rest) = trimmed
            .strip_prefix("Content-Length:")
            .or_else(|| trimmed.strip_prefix("content-length:"))
        {
            let len: usize = rest
                .trim()
                .parse()
                .map_err(|e| AcpError::Frame(format!("invalid Content-Length `{rest}`: {e}")))?;
            content_length = Some(len);
        }
        // 其他 header 忽略（ACP 可能发送 `Content-Type: application/json` 等）
    }

    let len = content_length
        .ok_or_else(|| AcpError::Frame("missing Content-Length header".to_string()))?;

    // Content-Length 无上限——本地客户端可
    // 声明任意大 len 使 server 分配巨量内存（OOM）。上限 256 MiB 与
    // web.fetch 等工具的输出上限一致，覆盖真实请求场景（payload 含 session
    // 历史可能达数 MB），超出则直接拒绝（fail-closed，不读 body）。
    if len > 256 * 1024 * 1024 {
        return Err(AcpError::Frame(format!(
            "Content-Length {len} exceeds maximum (256 MiB)"
        )));
    }

    // 2. 读 body
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await.map_err(AcpError::Io)?;
    Ok(buf)
}

/// 写一条 ACP 消息（Content-Length 帧）到 stdout。
async fn write_message(stdout: &SharedStdout, payload: &[u8]) -> Result<(), AcpError> {
    let mut out = stdout.lock().await;
    let header = format!("Content-Length: {}\r\n\r\n", payload.len());
    out.write_all(header.as_bytes()).await?;
    out.write_all(payload).await?;
    out.flush().await?;
    Ok(())
}

/// 写一条 JSON-RPC 消息（自动序列化 + 帧）。
async fn write_jsonrpc<T: serde::Serialize>(
    stdout: &SharedStdout,
    msg: &T,
) -> Result<(), AcpError> {
    let json = serde_json::to_vec(msg)?;
    write_message(stdout, &json).await
}

/// 写 parse error 响应（无法获取 request id）。
async fn write_parse_error(stdout: &SharedStdout, e: serde_json::Error) -> Result<(), AcpError> {
    // 此前发自定义 `minicoding/parseError` notification
    // ——非标准 JSON-RPC 行为，客户端无法按规范处理。按 JSON-RPC 2.0 规范
    // §5.1 发 -32700 Parse error 响应（id 用 0 占位——无法从损坏 payload 中提取
    // 原 id，标准行为即如此）。
    let err = RpcError::parse_error(e.to_string());
    let resp = Response::err(Id::Number(0), err);
    write_jsonrpc(stdout, &resp).await
}

/// 写 JSON-RPC 错误响应。
async fn write_error_response(
    stdout: &SharedStdout,
    id: Id,
    error: RpcError,
) -> Result<(), AcpError> {
    let resp = Response::err(id, error);
    write_jsonrpc(stdout, &resp).await
}

/// 写 JSON-RPC 成功响应。
async fn write_ok_response(
    stdout: &SharedStdout,
    id: Id,
    result: serde_json::Value,
) -> Result<(), AcpError> {
    let resp = Response::ok(id, result);
    write_jsonrpc(stdout, &resp).await
}

/// 分派 JSON-RPC 消息（Request 或 Notification）。
async fn dispatch_message(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
    msg_rx: &mut tokio::sync::mpsc::Receiver<serde_json::Value>,
    turn_gate: std::sync::Arc<tokio::sync::Mutex<()>>,
    msg: &serde_json::Value,
) -> Result<(), AcpError> {
    // 区分 Request（有 id）与 Notification（无 id）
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
            msg_rx,
            turn_gate.clone(),
            method,
            id.clone(),
            params,
        )
        .await
        {
            // Shutdown 是控制流信号，向上传递
            if matches!(e, AcpError::Shutdown) {
                return Err(e);
            }
            // 参数校验 / 协议错误尚未写出 JSON-RPC 响应：补发 -32602 错误响应，避免客户端永久挂起等待。
            if matches!(e, AcpError::Protocol(_) | AcpError::Json(_)) {
                let _ =
                    write_error_response(stdout, id, RpcError::new(-32602, e.to_string())).await;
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
async fn dispatch_request(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
    msg_rx: &mut tokio::sync::mpsc::Receiver<serde_json::Value>,
    turn_gate: std::sync::Arc<tokio::sync::Mutex<()>>,
    method: &str,
    id: Id,
    params: serde_json::Value,
) -> Result<(), AcpError> {
    match method {
        "initialize" => handle_initialize(stdout, id).await,
        "newConversation" => handle_new_conversation(mgr, stdout, id, params).await,
        "loadConversation" => handle_load_conversation(mgr, stdout, id, params).await,
        "prompt" => {
            //  并发 prompt 串行化（锁在 turn 全程持有，防双份事件转发）
            let _gate = turn_gate.lock().await;
            handle_prompt(mgr, stdout, msg_rx, id, params).await
        }
        "shutdown" => {
            write_ok_response(stdout, id, serde_json::json!({})).await?;
            Err(AcpError::Shutdown)
        }
        "resolvePermission" => handle_resolve_permission(mgr, stdout, id, params).await,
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

/// 分派 JSON-RPC Notification（无 id，不需响应）。
async fn dispatch_notification(
    mgr: &Arc<SessionManager>,
    _stdout: &SharedStdout,
    method: &str,
    params: serde_json::Value,
) {
    match method {
        "cancel" => {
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

/// `initialize` 处理：返回 agent 信息与能力。
async fn handle_initialize(stdout: &SharedStdout, id: Id) -> Result<(), AcpError> {
    let info = AgentInfo {
        name: "minicoding".to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        capabilities: AgentCapabilities {
            streaming: true,
            permissions: true,
            load_conversation: true,
        },
    };
    write_ok_response(stdout, id, serde_json::to_value(&info)?).await
}

/// `newConversation` 处理：构造 `ServerRuntimeParams` 并创建会话。
async fn handle_new_conversation(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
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
                id,
                serde_json::json!({"conversation_id": session_id}),
            )
            .await
        }
        Err(e) => write_error_response(stdout, id, RpcError::internal(e.to_string())).await,
    }
}

/// `loadConversation` 处理：校验 session 存在，返回元信息。
async fn handle_load_conversation(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
    id: Id,
    params: serde_json::Value,
) -> Result<(), AcpError> {
    #[derive(Debug, serde::Deserialize)]
    struct LoadParams {
        conversation_id: String,
    }
    let p: LoadParams = serde_json::from_value(params)?;
    match mgr.get_or_load(&p.conversation_id).await {
        Ok(_) => {
            write_ok_response(
                stdout,
                id,
                serde_json::json!({"conversation_id": p.conversation_id}),
            )
            .await
        }
        Err(_) => {
            write_error_response(
                stdout,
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

/// `prompt` 处理：后台 task 执行 turn，主循环转发事件为 `session/update` 通知，
/// turn 完成后返回最终响应。
async fn handle_prompt(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
    msg_rx: &mut tokio::sync::mpsc::Receiver<serde_json::Value>,
    id: Id,
    params: serde_json::Value,
) -> Result<(), AcpError> {
    let p: PromptParams = serde_json::from_value(params)?;
    let Ok(session) = mgr.get_or_load(&p.conversation_id).await else {
        write_error_response(
            stdout,
            id,
            RpcError::new(
                -32602,
                format!("conversation {} not found", p.conversation_id),
            ),
        )
        .await?;
        return Ok(());
    };

    // 先订阅已带 seq 的实时通道，避免 spawn turn task 后错过早期事件
    let mut rx = session.subscribe_sequenced();

    // 后台 task 执行 send_message_boxed
    let mgr_clone = mgr.clone();
    let sid_clone = p.conversation_id.clone();
    let text_clone = p.text.clone();
    let mut turn_task = tokio::spawn(async move {
        SessionManager::send_message_boxed(mgr_clone, sid_clone, text_clone).await
    });

    // 转发事件到 stdout 为 `session/update` 通知
    let conv_id = p.conversation_id.clone();
    loop {
        tokio::select! {
            biased;
            turn_result = &mut turn_task => {
                // 短超时排空尾事件（含仍在途中
                // 的 TurnEnd）——一次性 try_recv 会漏掉两跳后到达的事件。
                let tail = crate::server::turn_tail::drain_turn_tail(
                    &mut rx,
                    std::time::Duration::from_millis(500),
                )
                .await;
                for (seq, kind) in tail {
                    forward_event_as_update(stdout, &conv_id, seq, &kind).await?;
                }
                // 写最终响应
                match turn_result {
                    Ok(Ok(TurnOutcome::Finished(_) | TurnOutcome::Interrupted(_))) => {
                        write_ok_response(stdout, id, serde_json::json!({
                            "conversation_id": conv_id,
                            "status": "completed",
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
                        forward_event_as_update(stdout, &conv_id, seq, &kind).await?;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        // 经 session/update 发送
                        // lag 提示通知，客户端可据此重新 loadConversation 同步。
                        tracing::warn!(conversation_id = %conv_id, "ACP event consumer lagged");
                        let notif = Notification {
                            jsonrpc: Version,
                            method: "session/update".to_string(),
                            params: Some(serde_json::json!({
                                "conversation_id": conv_id,
                                "update": {
                                    "type": "agent_message",
                                    "text": "event stream lagged: some events were dropped; reload the conversation to re-sync",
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
                    handle_turn_message(mgr.clone(), stdout, m).await?;
                } else {
                    // stdin EOF：客户端断连，取消当前 turn 并结束。
                    // EOF 后挂起权限不会永久
                    // 悬挂——cancel 触发 turn Interrupted（其 id 经 turn_done
                    // 分支应答），未决 prompt 由 ServerPrompter 超时保护兜底
                    // （超时 Deny，见 prompter.rs）。此注释记录该闭环供后续
                    // 维护者核对。
                    tracing::info!(conversation_id = %conv_id, "ACP stdin EOF during turn");
                    let _ = mgr.cancel(&conv_id).await;
                    break;
                }
            }
        }
    }
    Ok(())
}

/// turn 期间收到的消息处理：`resolvePermission` 请求应答权限、`cancel` 通知
/// 中断 turn、其余请求回 `method_not_found`（turn 进行中不可用）。
async fn handle_turn_message(
    mgr: Arc<SessionManager>,
    stdout: &SharedStdout,
    m: serde_json::Value,
) -> Result<(), AcpError> {
    let method = m.get("method").and_then(|v| v.as_str()).unwrap_or("");
    match method {
        "resolvePermission" => {
            // turn 期间应答权限（否则 turn 等待决策而死锁）
            if m.get("id").is_some() {
                let rid = parse_id(m.get("id"))?;
                let params = m.get("params").cloned().unwrap_or(serde_json::Value::Null);
                if let Err(e) = handle_resolve_permission(mgr.clone(), stdout, rid, params).await {
                    // handle_resolve_permission 已写 error response，继续循环
                    tracing::warn!(error = %e, "ACP resolvePermission failed");
                }
            }
        }
        "cancel" => {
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
            // turn 进行中不支持的命令：Request 回错误，Notification 忽略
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
    id: Id,
    params: serde_json::Value,
) -> Result<(), AcpError> {
    let p: ResolvePermissionParams = serde_json::from_value(params)?;
    match mgr
        .resolve_permission(&p.conversation_id, &p.permission_id, p.decision)
        .await
    {
        Ok(()) => write_ok_response(stdout, id, serde_json::json!({"resolved": true})).await,
        Err(e) => write_error_response(stdout, id, RpcError::new(-32602, e.to_string())).await,
    }
}

/// 把 `EventKind` 转为 `session/update` 通知并写入 stdout。
///
/// `params.update` 字段直接是 `EventDto`（含 `seq` 与 `type`），客户端按 `type`
/// 分支处理（`token`/`tool_call_started`/`permission_requested`/...）。
async fn forward_event_as_update(
    stdout: &SharedStdout,
    conversation_id: &str,
    seq: u64,
    kind: &EventKind,
) -> Result<(), AcpError> {
    let dto = EventDto {
        seq,
        kind: kind.clone(),
    };
    let notif = Notification {
        jsonrpc: Version,
        method: "session/update".to_string(),
        params: Some(serde_json::json!({
            "conversation_id": conversation_id,
            "update": dto,
        })),
    };
    write_jsonrpc(stdout, &notif).await
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use camino::Utf8PathBuf;
    use minicoding_core::policy::PermissionMode;
    use minicoding_core::sandbox::SandboxPolicy;
    use std::time::Duration;

    fn test_params() -> ServerRuntimeParams {
        ServerRuntimeParams {
            provider_kind: "openai".to_string(),
            provider_name: None,
            api_base: "http://localhost:8080/v1".to_string(),
            api_key: "sk-test".to_string(),
            model: "gpt-4o".to_string(),
            workdir: Utf8PathBuf::from("."),
            system: None,
            permission_mode: PermissionMode::Default,
            sandbox_policy: SandboxPolicy::WorkspaceWrite {
                workdir: Utf8PathBuf::from("."),
                writable: Vec::new(),
            },
            timeout_sec: 120,
            max_retries: 3,
            small_model: None,
            turn_timeout_sec: 600,
            compress: true,
        }
    }

    /// 测试 helper：新建空 channel 传给 `dispatch_message`（无 turn 阻塞的测试用）。
    fn empty_msg_rx() -> tokio::sync::mpsc::Receiver<serde_json::Value> {
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        std::mem::drop(tx);
        rx
    }

    /// 用 `tokio::io::duplex` 捕获 stdout 写入的字节。
    /// 返回 (writer 端, 读端)：写入端包装为 `SharedStdout`，读端可调用
    /// `drain_reader` 拿到累计字节。`tokio::io::duplex` 的两端 A/B 互通：
    /// 写入 A 的字节从 B 可读，反之亦然。这里把 A 的写端用作 stdout，B 用作读端。
    async fn capture_stdout() -> (SharedStdout, tokio::io::DuplexStream) {
        let (client, server) = tokio::io::duplex(8 * 1024);
        // 把 client 端 split：只用 write 部分（tx）做 stdout；
        // rx 立即 drop（client 的 read 部分用不到——读端在 server 那侧）
        let (_rx, tx) = tokio::io::split(client);
        let writer: Box<dyn AsyncWrite + Send + Unpin> = Box::new(tx);
        (Arc::new(Mutex::new(writer)), server)
    }

    /// 从 duplex 的读端读取所有字节（用于断言）。
    /// 调用前应先 drop 对应的 `SharedStdout`，让写端关闭、读端收到 EOF。
    async fn drain_reader(rx: &mut tokio::io::DuplexStream) -> Vec<u8> {
        let mut buf = Vec::new();
        // 100ms timeout 防止意外未关闭写端时永久挂起
        let _ = tokio::time::timeout(Duration::from_millis(200), rx.read_to_end(&mut buf)).await;
        buf
    }

    #[tokio::test]
    async fn read_message_parses_content_length_frame() {
        let body = br#"{"jsonrpc":"2.0","method":"initialize","id":1}"#;
        let frame = format!("Content-Length: {}\r\n\r\n", body.len());
        let mut input = Vec::new();
        input.extend_from_slice(frame.as_bytes());
        input.extend_from_slice(body);

        let mut reader = BufReader::new(std::io::Cursor::new(input));
        let payload = read_message(&mut reader).await.unwrap();
        assert_eq!(payload, body);
    }

    #[tokio::test]
    async fn read_message_errors_without_content_length() {
        let frame = b"Content-Type: application/json\r\n\r\n{}";
        let mut reader = BufReader::new(std::io::Cursor::new(frame.to_vec()));
        let result = read_message(&mut reader).await;
        assert!(matches!(result, Err(AcpError::Frame(_))));
    }

    #[tokio::test]
    async fn write_message_emits_content_length_header() {
        let (stdout, mut rx) = capture_stdout().await;
        let body = br#"{"hello":"world"}"#;
        write_message(&stdout, body).await.unwrap();
        // 显式 drop stdout，让 duplex 写端关闭，drain_reader 才能读完
        drop(stdout);
        let captured = drain_reader(&mut rx).await;
        let raw = String::from_utf8_lossy(&captured);
        assert!(raw.starts_with("Content-Length: 17\r\n\r\n"));
        assert!(captured.ends_with(body));
    }

    #[tokio::test]
    async fn handle_initialize_returns_agent_info() {
        let (stdout, mut rx) = capture_stdout().await;
        handle_initialize(&stdout, Id::Number(1)).await.unwrap();
        drop(stdout);

        let captured = drain_reader(&mut rx).await;
        let raw = String::from_utf8_lossy(&captured);
        assert!(raw.contains("minicoding"));
        assert!(raw.contains("streaming"));
        // 应为 JSON-RPC response（含 result 字段）
        assert!(raw.contains("\"result\""));
    }

    #[tokio::test]
    async fn dispatch_unknown_method_returns_method_not_found() {
        let _lock = crate::server::test_support::ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let _guard = crate::server::test_support::EnvGuard::set(dir.path().to_str().expect("utf8"));
        let mgr = Arc::new(SessionManager::new(test_params(), Duration::from_secs(5)));
        let (stdout, mut rx) = capture_stdout().await;
        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 42,
            "method": "totally/unknown",
            "params": {},
        });
        dispatch_message(
            mgr,
            &stdout,
            &mut empty_msg_rx(),
            std::sync::Arc::new(tokio::sync::Mutex::new(())),
            &msg,
        )
        .await
        .unwrap();
        drop(stdout);
        let captured = drain_reader(&mut rx).await;
        let raw = String::from_utf8_lossy(&captured);
        assert!(raw.contains("-32601"));
    }

    #[tokio::test]
    async fn dispatch_cancel_notification_for_nonexistent_session_is_no_op() {
        let _lock = crate::server::test_support::ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let _guard = crate::server::test_support::EnvGuard::set(dir.path().to_str().expect("utf8"));
        let mgr = Arc::new(SessionManager::new(test_params(), Duration::from_secs(5)));
        let (stdout, mut rx) = capture_stdout().await;
        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "cancel",
            "params": {"conversation_id": "nonexistent"},
        });
        let result = dispatch_message(
            mgr,
            &stdout,
            &mut empty_msg_rx(),
            std::sync::Arc::new(tokio::sync::Mutex::new(())),
            &msg,
        )
        .await;
        assert!(result.is_ok());
        drop(stdout);
        let captured = drain_reader(&mut rx).await;
        // notification 无响应——stdout 应为空
        assert!(captured.is_empty(), "expected empty: captured");
    }

    #[tokio::test]
    async fn shutdown_returns_shutdown_error() {
        let _lock = crate::server::test_support::ENV_LOCK.lock().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let _guard = crate::server::test_support::EnvGuard::set(dir.path().to_str().expect("utf8"));
        let mgr = Arc::new(SessionManager::new(test_params(), Duration::from_secs(5)));
        let (stdout, _rx) = capture_stdout().await;
        let msg = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "shutdown",
        });
        let result = dispatch_message(
            mgr,
            &stdout,
            &mut empty_msg_rx(),
            std::sync::Arc::new(tokio::sync::Mutex::new(())),
            &msg,
        )
        .await;
        assert!(matches!(result, Err(AcpError::Shutdown)));
    }

    #[tokio::test]
    async fn parse_id_handles_numbers_and_strings() {
        assert_eq!(
            parse_id(Some(&serde_json::json!(42))).unwrap(),
            Id::Number(42)
        );
        assert_eq!(
            parse_id(Some(&serde_json::json!("abc"))).unwrap(),
            Id::String("abc".to_string())
        );
        assert!(parse_id(None).is_err());
        assert!(parse_id(Some(&serde_json::json!(true))).is_err());
    }
}
