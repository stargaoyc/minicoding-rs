//! ACP v1 stdio 线传输帧编解码与标准事件/权限消息映射（自 `server/acp.rs` 拆分）。
//!
//! 自动兼容两种 stdio 传输格式：
//! - **NDJSON（标准 2026 ACP v1，Zed / `JetBrains`）**：每行一条 JSON-RPC 2.0 消息（`\n` 分隔）；
//! - **Content-Length（LSP 风格兼容模式）**：`Content-Length: N\r\n\r\n{...}`。
//!
//! 收到首条非空输入行时自动探测客户端帧格式，并以相同格式写出后续所有响应、通知与双向权限请求。

use super::{AcpError, SharedStdout};
use minicoding_core::policy::{Decision, PermissionMode, PromptOption};
use minicoding_protocol::event::{EventDto, EventKind};
use minicoding_protocol::jsonrpc::{Notification, Version};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};

/// ACP agent 元信息（`initialize` 响应）。
#[derive(Debug, serde::Serialize)]
pub(super) struct AgentInfo {
    pub(super) name: String,
    pub(super) version: String,
    pub(super) capabilities: AgentCapabilities,
}

/// ACP 能力声明。
#[derive(Debug, serde::Serialize)]
pub(super) struct AgentCapabilities {
    pub(super) streaming: bool,
    pub(super) permissions: bool,
    pub(super) load_conversation: bool,
}

/// `newConversation` / 标准 ACP v1 `session/new` 请求参数。
#[derive(Debug, serde::Deserialize, Default)]
pub(super) struct NewConversationParams {
    #[serde(default)]
    pub(super) provider: Option<String>,
    #[serde(default)]
    pub(super) model: Option<String>,
    #[serde(default, alias = "cwd")]
    pub(super) workdir: Option<String>,
    #[serde(default)]
    pub(super) system: Option<String>,
    #[serde(default)]
    pub(super) permission_mode: Option<PermissionMode>,
    #[serde(default)]
    pub(super) confirm_danger: Option<bool>,
}

/// `prompt` / 标准 ACP v1 `session/prompt` 请求参数。
#[derive(Debug, serde::Deserialize)]
pub(super) struct PromptParams {
    #[serde(alias = "sessionId", alias = "session_id")]
    pub(super) conversation_id: String,
    #[serde(default)]
    pub(super) text: Option<String>,
    #[serde(default)]
    pub(super) prompt: Option<serde_json::Value>,
}

/// ACP v1 单个嵌入式资源块最大文本字节数（64 KiB，C-07 防单次上下文撑爆）。
const MAX_EMBEDDED_RESOURCE_BYTES: usize = 64 * 1024;
/// ACP v1 单条 prompt 最多允许的图片附件数（与 HTTP `POST /messages` 对齐，C-07）。
const MAX_ACP_IMAGE_ATTACHMENTS: usize = 4;

impl PromptParams {
    /// 将 ACP `prompt` / `session/prompt` 载荷解析为完整多模态 [`minicoding_core::model::UserInput`]：
    /// - `text` 块 → 文本段落；
    /// - `image` 块（`data` Base64 + `mimeType`/`mime`）→ `Attachment::Image`（受 4 图 / 4 MiB C-07 上限约束）；
    /// - `resource` / `resource_link`（`embeddedContext`）→ `<embedded_context>` 边界块（C-05/C-07）。
    pub(super) fn into_user_input(self) -> Result<minicoding_core::model::UserInput, AcpError> {
        use minicoding_core::model::{Attachment, ContextHint, UserInput};

        if let Some(t) = self.text {
            return Ok(UserInput::from_text(t));
        }
        let Some(p) = self.prompt else {
            return Err(AcpError::Protocol(
                "prompt requires `text` or ACP v1 `prompt` content blocks".to_string(),
            ));
        };
        if let Some(s) = p.as_str() {
            return Ok(UserInput::from_text(s.to_string()));
        }
        let Some(arr) = p.as_array() else {
            return Err(AcpError::Protocol(
                "prompt requires `text` or ACP v1 `prompt` content blocks".to_string(),
            ));
        };

        let mut text_parts: Vec<String> = Vec::new();
        let mut attachments: Vec<Attachment> = Vec::new();
        for block in arr {
            let kind = block
                .get("type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("text");
            match kind {
                "image" => {
                    if attachments.len() >= MAX_ACP_IMAGE_ATTACHMENTS {
                        return Err(AcpError::Protocol(format!(
                            "prompt exceeds max {MAX_ACP_IMAGE_ATTACHMENTS} image attachments (C-07)"
                        )));
                    }
                    attachments.push(parse_acp_image_block(block)?);
                }
                "resource" | "resource_link" => {
                    if let Some(formatted) = parse_acp_resource_block(block) {
                        text_parts.push(formatted);
                    }
                }
                _ => {
                    if let Some(t) = block.get("text").and_then(serde_json::Value::as_str) {
                        text_parts.push(t.to_string());
                    }
                }
            }
        }

        if text_parts.is_empty() && attachments.is_empty() {
            return Err(AcpError::Protocol(
                "prompt requires at least one text, image, or embedded resource block".to_string(),
            ));
        }

        Ok(UserInput {
            text: text_parts.join("\n"),
            attachments,
            context_hint: ContextHint::default(),
        })
    }
}

fn parse_acp_image_block(
    block: &serde_json::Value,
) -> Result<minicoding_core::model::Attachment, AcpError> {
    use minicoding_core::model::Attachment;
    use minicoding_core::runtime::MAX_IMAGE_ATTACHMENT_BYTES;

    let max_b64_len = (MAX_IMAGE_ATTACHMENT_BYTES / 3 + 2) * 4;
    let Some(data_b64) = block.get("data").and_then(serde_json::Value::as_str) else {
        return Err(AcpError::Protocol(
            "ACP image block missing base64 `data` field".to_string(),
        ));
    };
    if data_b64.len() > max_b64_len {
        return Err(AcpError::Protocol(
            "ACP image attachment exceeds 4 MiB limit (C-07)".to_string(),
        ));
    }
    let mime = block
        .get("mimeType")
        .or_else(|| block.get("mime"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("image/png");
    let att: Attachment = serde_json::from_value(serde_json::json!({
        "type": "image",
        "mime": mime,
        "data": data_b64,
    }))
    .map_err(|e| AcpError::Protocol(format!("invalid ACP image block: {e}")))?;
    if let Attachment::Image { ref data, .. } = att
        && data.len() > MAX_IMAGE_ATTACHMENT_BYTES
    {
        return Err(AcpError::Protocol(
            "ACP image attachment exceeds 4 MiB limit (C-07)".to_string(),
        ));
    }
    Ok(att)
}

fn parse_acp_resource_block(block: &serde_json::Value) -> Option<String> {
    let inner = block.get("resource").unwrap_or(block);
    let uri = inner
        .get("uri")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown");
    if let Some(raw_text) = inner.get("text").and_then(serde_json::Value::as_str) {
        let mut end = raw_text.len().min(MAX_EMBEDDED_RESOURCE_BYTES);
        while end > 0 && !raw_text.is_char_boundary(end) {
            end -= 1;
        }
        let clipped = &raw_text[..end];
        let safe_body = minicoding_core::policy::redact(clipped);
        Some(format!(
            "<embedded_context uri=\"{uri}\">\n{safe_body}\n</embedded_context>"
        ))
    } else {
        inner
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(|name| format!("<embedded_context uri=\"{uri}\" name=\"{name}\" />"))
    }
}

/// `resolvePermission` / `session/resolve_permission` 请求参数。
#[derive(Debug, serde::Deserialize)]
pub(super) struct ResolvePermissionParams {
    #[serde(alias = "sessionId", alias = "session_id")]
    pub(super) conversation_id: String,
    #[serde(alias = "permissionId")]
    pub(super) permission_id: String,
    pub(super) decision: Decision,
}

/// `cancel` / 标准 ACP v1 `session/cancel` 通知参数。
#[derive(Debug, serde::Deserialize)]
pub(super) struct CancelParams {
    #[serde(alias = "sessionId", alias = "session_id")]
    pub(super) conversation_id: String,
}

/// 标准 ACP v1 `session/set_mode` 请求参数。
#[derive(Debug, serde::Deserialize)]
pub(super) struct SetModeParams {
    #[serde(alias = "sessionId", alias = "session_id")]
    pub(super) conversation_id: String,
    #[serde(alias = "modeId", alias = "permission_mode")]
    pub(super) mode: PermissionMode,
    #[serde(default)]
    pub(super) confirm_danger: Option<bool>,
}

/// stdio 帧格式（首帧自动探测）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WireFormat {
    /// LSP 风格 `Content-Length: N\r\n\r\n<body>`（默认兼容既有单测与旧客户端）。
    ContentLength = 0,
    /// 标准 ACP v1 每行一条 JSON-RPC 2.0 消息（NDJSON）。
    Ndjson = 1,
}

/// 线程安全帧格式标志（允许 reader task 首帧探测后即时同步 writer 侧）。
pub(super) struct SharedWireFormat(AtomicU8);

impl SharedWireFormat {
    pub(super) const fn new(initial: WireFormat) -> Self {
        Self(AtomicU8::new(initial as u8))
    }

    pub(super) fn get(&self) -> WireFormat {
        if self.0.load(Ordering::Relaxed) == WireFormat::Ndjson as u8 {
            WireFormat::Ndjson
        } else {
            WireFormat::ContentLength
        }
    }

    pub(super) fn set(&self, fmt: WireFormat) {
        self.0.store(fmt as u8, Ordering::Relaxed);
    }
}

static NEXT_AGENT_REQ_ID: AtomicU64 = AtomicU64::new(10_000);

pub(super) fn next_agent_request_id() -> u64 {
    NEXT_AGENT_REQ_ID.fetch_add(1, Ordering::Relaxed)
}

/// 读一条 ACP 消息，同时支持标准 ACP v1 NDJSON 行与 `Content-Length` 帧，返回 `(payload, detected_format)`。
pub(super) async fn read_message_auto<R>(
    reader: &mut BufReader<R>,
) -> Result<(Vec<u8>, WireFormat), AcpError>
where
    R: AsyncReadExt + Unpin,
{
    const MAX_NDJSON_LINE: usize = 16 * 1024 * 1024;
    const MAX_HEADER_LINE: usize = 64 * 1024;

    // 跳过前置空行并探测首行是裸 JSON 还是 HTTP/LSP Header
    let first_line = loop {
        match crate::server::bounded_io::read_line_bounded(reader, MAX_NDJSON_LINE).await {
            Ok(Some(Ok(l))) => {
                let trimmed = l.trim();
                if trimmed.is_empty() {
                    continue;
                }
                break l;
            }
            Ok(Some(Err(()))) => {
                return Err(AcpError::Frame(format!(
                    "NDJSON line exceeds {MAX_NDJSON_LINE} bytes"
                )));
            }
            Ok(None) => {
                return Err(AcpError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "stdin EOF while reading frame",
                )));
            }
            Err(e) => return Err(AcpError::Io(e)),
        }
    };

    let first_trimmed = first_line.trim();
    if first_trimmed.starts_with('{') || first_trimmed.starts_with('[') {
        return Ok((first_trimmed.as_bytes().to_vec(), WireFormat::Ndjson));
    }

    // LSP Content-Length 帧解析
    let mut content_length: Option<usize> = parse_content_length_header(first_trimmed)?;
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
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some(len) = parse_content_length_header(trimmed)? {
            content_length = Some(len);
        }
    }

    let len = content_length
        .ok_or_else(|| AcpError::Frame("missing Content-Length header".to_string()))?;
    if len > 256 * 1024 * 1024 {
        return Err(AcpError::Frame(format!(
            "Content-Length {len} exceeds maximum (256 MiB)"
        )));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await.map_err(AcpError::Io)?;
    Ok((buf, WireFormat::ContentLength))
}

fn parse_content_length_header(trimmed: &str) -> Result<Option<usize>, AcpError> {
    if let Some(rest) = trimmed
        .strip_prefix("Content-Length:")
        .or_else(|| trimmed.strip_prefix("content-length:"))
    {
        let len: usize = rest
            .trim()
            .parse()
            .map_err(|e| AcpError::Frame(format!("invalid Content-Length `{rest}`: {e}")))?;
        return Ok(Some(len));
    }
    Ok(None)
}

/// 按当前线格式向 stdout 写出单帧载荷。
pub(super) async fn write_framed(
    stdout: &SharedStdout,
    format: WireFormat,
    payload: &[u8],
) -> Result<(), AcpError> {
    let mut out = stdout.lock().await;
    match format {
        WireFormat::ContentLength => {
            let header = format!("Content-Length: {}\r\n\r\n", payload.len());
            out.write_all(header.as_bytes()).await?;
            out.write_all(payload).await?;
        }
        WireFormat::Ndjson => {
            out.write_all(payload).await?;
            out.write_all(b"\n").await?;
        }
    }
    out.flush().await?;
    Ok(())
}

/// 将内部 `EventKind` 构造为标准 ACP v1 `session/update` 通知载荷（保留 `sessionId` 与 `sessionUpdate` 判别字段）。
#[must_use]
pub(super) fn build_acp_v1_session_update(
    session_id: &str,
    seq: u64,
    kind: &EventKind,
) -> Option<serde_json::Value> {
    let update = match kind {
        EventKind::Token { text } => serde_json::json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": text },
        }),
        EventKind::ReasoningDelta { text } => serde_json::json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": { "type": "text", "text": text },
        }),
        EventKind::ToolCallStarted {
            call_id,
            tool,
            input,
        } => {
            let locations = extract_acp_locations(input);
            let mut obj = serde_json::json!({
                "sessionUpdate": "tool_call",
                "toolCallId": call_id,
                "name": tool,
                "title": format!("Running {tool}"),
                "kind": acp_tool_kind(tool),
                "status": "in_progress",
                "rawInput": input,
            });
            if !locations.is_empty()
                && let Some(map) = obj.as_object_mut()
            {
                map.insert("locations".to_string(), serde_json::Value::Array(locations));
            }
            obj
        }
        EventKind::ToolCallFinished { call_id, result } => serde_json::json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": call_id,
            "status": if result.is_error { "failed" } else { "completed" },
            "rawOutput": result.content,
        }),
        EventKind::LlmRetrying {
            attempt,
            max_retries,
            delay_ms,
            reason,
        } => serde_json::json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": {
                "type": "text",
                "text": format!("[retrying {attempt}/{max_retries} in {}s: {reason}]\n", delay_ms.div_ceil(1000).max(1)),
            },
        }),
        EventKind::PermissionRequested { .. }
        | EventKind::TurnEnd { .. }
        | EventKind::MessageAppended { .. } => return None,
        other => {
            let dto = EventDto {
                seq,
                kind: other.clone(),
            };
            serde_json::json!({
                "sessionUpdate": "_minicoding_event",
                "event": dto,
            })
        }
    };

    Some(serde_json::json!({
        "jsonrpc": Version,
        "method": "session/update",
        "params": {
            "sessionId": session_id,
            "update": update,
        }
    }))
}

fn extract_acp_locations(input: &serde_json::Value) -> Vec<serde_json::Value> {
    let mut locations = Vec::new();
    let line = input
        .get("line")
        .or_else(|| input.get("start_line"))
        .or_else(|| input.get("offset"))
        .and_then(serde_json::Value::as_u64);
    for key in ["path", "file"] {
        if let Some(p) = input
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let mut loc = serde_json::json!({ "path": p });
            if let Some(ln) = line
                && let Some(m) = loc.as_object_mut()
            {
                m.insert("line".to_string(), serde_json::json!(ln));
            }
            locations.push(loc);
        }
    }
    locations
}

/// 标准 ACP v1 `elicitation/create` 响应解析结果（遵循 2026-07-28 稳定规范：未知 action 视为 `Cancel`）。
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ElicitationOutcome {
    Accept(Option<serde_json::Value>),
    Decline,
    Cancel,
}

/// 构造标准 ACP v1 双向 `elicitation/create` 表单模式 JSON-RPC Request（Agent → Client）。
///
/// 遵循 ACP v1 规范：显式声明必填 `"mode": "form"`（不依赖 MCP 缺省回退）。
#[must_use]
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn build_acp_elicitation_request(
    req_id: u64,
    session_id: &str,
    message: &str,
    requested_schema: &serde_json::Value,
) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": Version,
        "id": req_id,
        "method": "elicitation/create",
        "params": {
            "mode": "form",
            "sessionId": session_id,
            "message": message,
            "requestedSchema": requested_schema,
        }
    })
}

/// 构造标准 ACP v1 双向 `elicitation/create` URL 模式 JSON-RPC Request（敏感/外部 OAuth 交互专用）。
#[must_use]
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn build_acp_url_elicitation_request(
    req_id: u64,
    session_id: &str,
    elicitation_id: &str,
    message: &str,
    url: &str,
) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": Version,
        "id": req_id,
        "method": "elicitation/create",
        "params": {
            "mode": "url",
            "sessionId": session_id,
            "elicitationId": elicitation_id,
            "message": message,
            "url": url,
        }
    })
}

/// 解析客户端对 `elicitation/create` 的 JSON-RPC Response（`accept` / `decline` / `cancel`，未知动作 fail-closed 映射为 `Cancel`）。
#[must_use]
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn parse_acp_elicitation_response(
    response_msg: &serde_json::Value,
) -> ElicitationOutcome {
    let Some(result) = response_msg.get("result") else {
        return ElicitationOutcome::Cancel;
    };
    match result.get("action").and_then(serde_json::Value::as_str) {
        Some("accept") => ElicitationOutcome::Accept(result.get("content").cloned()),
        Some("decline") => ElicitationOutcome::Decline,
        _ => ElicitationOutcome::Cancel,
    }
}

fn acp_tool_kind(tool: &str) -> &'static str {
    if tool.starts_with("fs.read") || tool.starts_with("fs.list") || tool.starts_with("fs.glob") {
        "read"
    } else if tool.starts_with("fs.grep")
        || tool.starts_with("repo.")
        || tool.starts_with("lsp.")
        || tool.starts_with("tool.search")
    {
        "search"
    } else if tool.starts_with("fs.write")
        || tool.starts_with("fs.edit")
        || tool.starts_with("fs.multiedit")
        || tool.starts_with("git.apply")
    {
        "edit"
    } else if tool.starts_with("fs.delete") {
        "delete"
    } else if tool.starts_with("shell.") {
        "execute"
    } else if tool.starts_with("web.") {
        "fetch"
    } else {
        "other"
    }
}

/// 构造标准 ACP v1 双向 `session/request_permission` JSON-RPC Request（Agent → Client）。
#[must_use]
pub(super) fn build_acp_permission_request(
    req_id: u64,
    session_id: &str,
    permission_id: &str,
    tool: &str,
    summary: &str,
    options: &[PromptOption],
) -> serde_json::Value {
    let mut acp_options = Vec::with_capacity(options.len().max(2));
    for opt in options {
        let (option_id, name, kind) = match opt {
            PromptOption::AllowOnce => ("allow_once", "Allow once", "allow_once"),
            PromptOption::AllowAlways => ("allow_always", "Allow always", "allow_always"),
            PromptOption::DenyOnce => ("reject_once", "Reject once", "reject_once"),
            PromptOption::DenyAlways => ("reject_always", "Reject always", "reject_always"),
        };
        acp_options.push(serde_json::json!({
            "optionId": option_id,
            "name": name,
            "kind": kind,
        }));
    }
    if acp_options.is_empty() {
        acp_options.push(serde_json::json!({
            "optionId": "allow_once",
            "name": "Allow once",
            "kind": "allow_once",
        }));
        acp_options.push(serde_json::json!({
            "optionId": "reject_once",
            "name": "Reject once",
            "kind": "reject_once",
        }));
    }

    serde_json::json!({
        "jsonrpc": Version,
        "id": req_id,
        "method": "session/request_permission",
        "params": {
            "sessionId": session_id,
            "toolCall": {
                "toolCallId": permission_id,
                "name": tool,
                "title": summary,
                "kind": acp_tool_kind(tool),
                "status": "pending",
            },
            "options": acp_options,
        }
    })
}

/// 解析客户端对 `session/request_permission` 的 JSON-RPC Response（`result.outcome` → `Decision`）。
///
/// 遵循 ACP v1 安全要求：未识别的 outcome 绝不视为放行（fail-closed 返回 `Decision::Deny`）。
#[must_use]
pub(super) fn parse_acp_permission_outcome(response_msg: &serde_json::Value) -> Decision {
    let Some(outcome) = response_msg.get("result").and_then(|r| r.get("outcome")) else {
        return Decision::Deny("ACP permission response missing outcome".to_string());
    };
    let kind = outcome
        .get("outcome")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("cancelled");
    if kind != "selected" {
        return Decision::Deny("ACP client cancelled permission request".to_string());
    }
    match outcome.get("optionId").and_then(serde_json::Value::as_str) {
        Some("allow_once" | "allow") => Decision::Allow,
        Some("allow_always") => Decision::AllowAlways,
        Some("reject_always" | "deny_always") => {
            Decision::DenyAlways("rejected by ACP client".to_string())
        }
        _ => Decision::Deny("rejected by ACP client".to_string()),
    }
}

/// 构造兼容旧版客户端的 `session/update` 通知（`ContentLength` 模式）。
#[must_use]
pub(super) fn build_legacy_session_update(
    conversation_id: &str,
    seq: u64,
    kind: &EventKind,
) -> Notification {
    let dto = EventDto {
        seq,
        kind: kind.clone(),
    };
    Notification {
        jsonrpc: Version,
        method: "session/update".to_string(),
        params: Some(serde_json::json!({
            "sessionId": conversation_id,
            "conversation_id": conversation_id,
            "update": dto,
        })),
    }
}
