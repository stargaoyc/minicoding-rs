//! 纯标准 ACP v1 NDJSON stdio 线传输帧编解码与事件/权限消息映射（自 `server/acp.rs` 拆分）。
//!
//! 严格遵循 2026 标准 ACP v1 NDJSON 传输规范（Zed / `JetBrains`）：
//! 每行一条 JSON-RPC 2.0 消息（`\n` 分隔，单行上限 16 MiB），不再维护旧版 `Content-Length` 双轨协议。

use super::{AcpError, SharedStdout};
use minicoding_core::policy::{Decision, PermissionMode, PromptOption};
use minicoding_protocol::event::{EventDto, EventKind};
use minicoding_protocol::jsonrpc::Version;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};

/// 标准 ACP v1 `session/new` 请求参数。
#[derive(Debug, serde::Deserialize, Default)]
pub(super) struct NewSessionParams {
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

/// 标准 ACP v1 `session/prompt` 请求参数。
#[derive(Debug, serde::Deserialize)]
pub(super) struct PromptParams {
    #[serde(alias = "session_id")]
    #[serde(rename = "sessionId")]
    pub(super) session_id: String,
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

/// ACP v1 允许的图片附件 MIME 白名单（解码 Base64 前前置校验，阻断 SVG/非法类型解码分配，C-07）。
const ALLOWED_ACP_IMAGE_MIMES: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/gif"];

fn parse_acp_image_block(
    block: &serde_json::Value,
) -> Result<minicoding_core::model::Attachment, AcpError> {
    use minicoding_core::model::Attachment;
    use minicoding_core::runtime::MAX_IMAGE_ATTACHMENT_BYTES;

    let mime = block
        .get("mimeType")
        .or_else(|| block.get("mime"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("image/png");
    let norm_mime = mime.trim().to_ascii_lowercase();
    if !ALLOWED_ACP_IMAGE_MIMES.contains(&norm_mime.as_str()) {
        return Err(AcpError::Protocol(format!(
            "unsupported ACP image mime `{mime}` (allowed: image/png, image/jpeg, image/webp, image/gif)"
        )));
    }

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
    let att: Attachment = serde_json::from_value(serde_json::json!({
        "type": "image",
        "mime": norm_mime,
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
    let uri = minicoding_core::util::sanitize_xml_attr(
        inner
            .get("uri")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("unknown"),
    );
    if let Some(raw_text) = inner.get("text").and_then(serde_json::Value::as_str) {
        let mut end = raw_text.len().min(MAX_EMBEDDED_RESOURCE_BYTES);
        while end > 0 && !raw_text.is_char_boundary(end) {
            end -= 1;
        }
        let clipped = &raw_text[..end];
        let redacted = minicoding_core::policy::redact(clipped);
        // C-05：大小写不敏感转义闭合标签，防止嵌入式资源正文提前闭合 `<embedded_context>` 数据边界。
        let safe_body =
            minicoding_core::util::escape_closing_tag_ci(&redacted, "</embedded_context>");
        Some(format!(
            "<embedded_context uri=\"{uri}\">\n{safe_body}\n</embedded_context>"
        ))
    } else {
        inner
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(|name| {
                let safe_name = minicoding_core::util::sanitize_xml_attr(name);
                format!("<embedded_context uri=\"{uri}\" name=\"{safe_name}\" />")
            })
    }
}

/// 标准 ACP v1 `session/cancel` 通知参数。
#[derive(Debug, serde::Deserialize)]
pub(super) struct CancelParams {
    #[serde(alias = "session_id")]
    #[serde(rename = "sessionId")]
    pub(super) session_id: String,
}

/// 标准 ACP v1 `session/set_mode` 请求参数。
#[derive(Debug, serde::Deserialize)]
pub(super) struct SetModeParams {
    #[serde(alias = "session_id")]
    #[serde(rename = "sessionId")]
    pub(super) session_id: String,
    #[serde(alias = "modeId", alias = "permission_mode")]
    pub(super) mode: PermissionMode,
    #[serde(default)]
    pub(super) confirm_danger: Option<bool>,
}

static NEXT_AGENT_REQ_ID: AtomicU64 = AtomicU64::new(10_000);

pub(super) fn next_agent_request_id() -> u64 {
    NEXT_AGENT_REQ_ID.fetch_add(1, Ordering::Relaxed)
}

/// 读取一条标准 ACP v1 NDJSON 消息（跳过空行，单行硬上限 16 MiB，拒绝非 JSON 帧）。
pub(super) async fn read_ndjson_message<R>(reader: &mut BufReader<R>) -> Result<Vec<u8>, AcpError>
where
    R: AsyncReadExt + Unpin,
{
    const MAX_NDJSON_LINE: usize = 16 * 1024 * 1024;

    loop {
        match crate::server::bounded_io::read_line_bounded(reader, MAX_NDJSON_LINE).await {
            Ok(Some(Ok(l))) => {
                let trimmed = l.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if !trimmed.starts_with('{') && !trimmed.starts_with('[') {
                    return Err(AcpError::Frame(
                        "ACP v1 stdio requires NDJSON lines starting with `{` or `[`".to_string(),
                    ));
                }
                return Ok(trimmed.as_bytes().to_vec());
            }
            Ok(Some(Err(()))) => {
                return Err(AcpError::Frame(format!(
                    "NDJSON line exceeds {MAX_NDJSON_LINE} bytes"
                )));
            }
            Ok(None) => {
                return Err(AcpError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "stdin EOF while reading NDJSON frame",
                )));
            }
            Err(e) => return Err(AcpError::Io(e)),
        }
    }
}

/// 按标准 ACP v1 NDJSON 格式向 stdout 写出单行 JSON 载荷。
pub(super) async fn write_ndjson_line(
    stdout: &SharedStdout,
    payload: &[u8],
) -> Result<(), AcpError> {
    let mut out = stdout.lock().await;
    out.write_all(payload).await?;
    out.write_all(b"\n").await?;
    out.flush().await?;
    Ok(())
}

/// 将内部 `EventKind` 构造为标准 ACP v1 `session/update` 通知载荷（保留 `sessionId` 与 `sessionUpdate` 判别字段；
/// 传入会话 `workdir` 时将相对工具路径解析为绝对路径并确保 `locations[].line` 严格为 1-based）。
#[must_use]
pub(super) fn build_acp_v1_session_update(
    session_id: &str,
    seq: u64,
    kind: &EventKind,
    workdir: Option<&camino::Utf8Path>,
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
            let locations = extract_acp_locations(input, workdir);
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

/// 构造标准 ACP `usage_update` 通知（2026-06 稳定规范：推送当前上下文窗口占用与可选累计美元费用）。
///
/// 遵循规范：`size == 0`（无有效上下文窗口）时返回 `None`，不发送无效零值。
#[must_use]
pub(super) fn build_acp_usage_update(
    session_id: &str,
    used: usize,
    size: usize,
    cost_usd: f64,
) -> Option<serde_json::Value> {
    if size == 0 {
        return None;
    }
    let mut update = serde_json::json!({
        "sessionUpdate": "usage_update",
        "used": used,
        "size": size,
    });
    if cost_usd.is_finite()
        && cost_usd > 0.0
        && let Some(map) = update.as_object_mut()
    {
        map.insert(
            "cost".to_string(),
            serde_json::json!({
                "amount": (cost_usd * 1_000_000.0).round() / 1_000_000.0,
                "currency": "USD",
            }),
        );
    }
    Some(serde_json::json!({
        "jsonrpc": Version,
        "method": "session/update",
        "params": {
            "sessionId": session_id,
            "update": update,
        }
    }))
}

/// 构造标准 ACP `session_info_update` 通知（2026-03 稳定规范：实时推送会话标题等元数据变更）。
#[must_use]
pub(super) fn build_acp_session_info_update(session_id: &str, title: &str) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": Version,
        "method": "session/update",
        "params": {
            "sessionId": session_id,
            "update": {
                "sessionUpdate": "session_info_update",
                "title": title,
            }
        }
    })
}

/// 提取符合 ACP 1.0 规范的工具调用定位列表（绝对路径 + 严格 1-based 行号）。
fn extract_acp_locations(
    input: &serde_json::Value,
    workdir: Option<&camino::Utf8Path>,
) -> Vec<serde_json::Value> {
    let mut locations = Vec::new();
    // `line` 与 `start_line` 已是 1-based；`fs.read` 的 `offset` 是 0-based，需 +1 转为 ACP 1.0 要求的 1-based 行号。
    let line = input
        .get("line")
        .or_else(|| input.get("start_line"))
        .and_then(serde_json::Value::as_u64)
        .map(|n| n.max(1))
        .or_else(|| {
            input
                .get("offset")
                .and_then(serde_json::Value::as_u64)
                .map(|off| off.saturating_add(1))
        });
    for key in ["path", "file"] {
        if let Some(p) = input
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let resolved_path = match workdir {
                Some(wd) if !std::path::Path::new(p).is_absolute() => wd.join(p).to_string(),
                _ => p.to_string(),
            };
            let mut loc = serde_json::json!({ "path": resolved_path });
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

/// ACP v1/v2 客户端声明的 Elicitation 交互能力（经 `initialize` 握手协商）。
///
/// 严格遵循 2026 ACP 规范：空对象 `elicitation: {}` 表示不支持任何模式（绝不隐式回退为 `form`），
/// 且需要 `url` 模式的外部/敏感确认绝不降级为 `form`。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct AcpClientCapabilities {
    pub(super) elicitation_form: bool,
    pub(super) elicitation_url: bool,
}

/// 从 `initialize` 请求的 `params.clientCapabilities`（ACP v1）或 `params.capabilities`（ACP v2 Preview）
/// 解析客户端 Elicitation 能力。
#[must_use]
pub(super) fn parse_client_capabilities(params: &serde_json::Value) -> AcpClientCapabilities {
    let Some(elicit) = params
        .get("clientCapabilities")
        .or_else(|| params.get("capabilities"))
        .and_then(|c| c.get("elicitation"))
        .and_then(serde_json::Value::as_object)
    else {
        return AcpClientCapabilities::default();
    };
    let is_enabled = |key: &str| {
        elicit
            .get(key)
            .is_some_and(|v| !v.is_null() && v.as_bool() != Some(false))
    };
    AcpClientCapabilities {
        elicitation_form: is_enabled("form"),
        elicitation_url: is_enabled("url"),
    }
}

/// `ui.ask` 桥接至 ACP `elicitation/create` (`mode: "form"`) 时使用的标准 JSON Schema。
#[must_use]
pub(super) fn ui_ask_form_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "confirm": {
                "type": "boolean",
                "title": "Confirm"
            },
            "note": {
                "type": "string",
                "title": "Optional note"
            }
        },
        "required": ["confirm"]
    })
}

/// 标准 ACP v1 `elicitation/create` 响应解析结果（遵循 2026-07-28 稳定规范：未知 action 视为 `Cancel`）。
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

/// 将 ACP `elicitation/create` 响应映射为 `ui.ask` 消费的 `Decision`（fail-closed）。
#[must_use]
pub(super) fn elicitation_outcome_to_decision(outcome: ElicitationOutcome) -> Decision {
    match outcome {
        ElicitationOutcome::Accept(Some(content)) => {
            let confirmed = content
                .get("confirm")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(true);
            if confirmed {
                Decision::Allow
            } else {
                let note = content
                    .get("note")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("declined in elicitation form");
                Decision::Deny(note.to_string())
            }
        }
        ElicitationOutcome::Accept(None) => Decision::Allow,
        ElicitationOutcome::Decline => Decision::Deny("declined by ACP client".to_string()),
        ElicitationOutcome::Cancel => Decision::Deny("cancelled by ACP client".to_string()),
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

#[cfg(test)]
mod image_mime_tests {
    use super::*;

    #[test]
    fn parse_acp_image_block_rejects_svg_before_decoding() {
        let err = parse_acp_image_block(&serde_json::json!({
            "type": "image",
            "mimeType": "image/svg+xml",
            "data": "not-even-valid-base64!!!"
        }))
        .expect_err("svg mime must be rejected upfront");
        assert!(err.to_string().contains("unsupported ACP image mime"));

        let ok = parse_acp_image_block(&serde_json::json!({
            "type": "image",
            "mimeType": "IMAGE/PNG",
            "data": "AQID"
        }))
        .expect("png ok");
        assert!(matches!(
            ok,
            minicoding_core::model::Attachment::Image { mime, data }
                if mime == "image/png" && data == vec![1, 2, 3]
        ));
    }
}
