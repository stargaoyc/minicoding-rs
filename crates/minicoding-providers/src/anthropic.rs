//! Anthropic provider（`/v1/messages` 事件流，`features.md` ）。
//!
//! 通过 `reqwest` 发起 POST `{api_base}/v1/messages`，`stream: true`，按 SSE 协议解析
//! 响应。与 `OpenAI` 的关键差异：
//!
//! - **system 分离**：system prompt 是顶层 `system` 字段，不放入 `messages`；
//! - **鉴权头**：`x-api-key` + `anthropic-version: 2023-06-01`（非 `Bearer`）；
//! - **事件流**：按 JSON `type` 字段分派（`content_block_start`/`content_block_delta`/
//!   `message_delta`/`message_stop`），非 `choices[].delta`；
//! - **工具调用**：`tool_use` content block + `input_json_delta` 分片（index 对齐）；
//! - **Vision**：`image` content block（base64 `source`），`supports_vision: true`。
//!
//! HTTP 状态码映射同 `OpenAI`：429 → `RateLimited`（携带 `Retry-After`），5xx → `Server`，
//! 其它 4xx → `Client`。重试由 `RetryProvider` 装饰。

use minicoding_core::model::{ContentBlock, LlmError, Message, Role, StopReason, ToolContent};
use minicoding_core::provider::{
    BoxFuture, BoxStream, Capabilities, ChatRequest, Delta, LlmProvider, Tokenizer, ToolCallDelta,
    Usage,
};
#[cfg(test)]
use reqwest::header::RETRY_AFTER;
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderValue};
use serde_json::{Value, json};
use std::sync::Arc;
use tracing::debug;

/// Provider 标识。
pub const PROVIDER_ID: &str = "anthropic";

/// Anthropic API 版本头（见 `design.md` §4.2）。
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// Anthropic LLM provider。
///
/// 构造后通过 `Arc<dyn LlmProvider>` 注入 Runtime。token 计数为近似（Anthropic 未公开
/// 分词器，按 4 字符 ≈ 1 token 估算，`design.md` §4.4）。
pub struct AnthropicProvider {
    /// 自定义显示名（`None` 时回退到 `PROVIDER_ID`）。
    display_name: Option<String>,
    api_base: String,
    /// 凭证重解析器（每次请求 resolve，缓存 ≤TTL；不再持有构造期一次性快照）。
    resolver: Arc<crate::common::CredentialResolver>,
    model: String,
    client: reqwest::Client,
    tokenizer: Arc<ApproxTokenizer>,
    /// 显式多模态覆盖（来自 `[provider] supports_vision = true|false`），优先于内置模型目录。
    supports_vision_override: Option<bool>,
}

impl std::fmt::Debug for AnthropicProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AnthropicProvider")
            .field("display_name", &self.display_name)
            .field("api_base", &self.api_base)
            .field("model", &self.model)
            // 不输出凭证内容（C-04：日志脱敏）
            .field("api_key", &"<resolver>")
            .finish_non_exhaustive()
    }
}

impl AnthropicProvider {
    /// 构造 provider。
    ///
    /// `api_base` 形如 `https://api.anthropic.com`（无需尾部 `/`，构造时拼 `/v1/messages`）。
    ///
    /// # Errors
    /// `reqwest::Client` 初始化失败 → [`LlmError::Network`]
    pub fn new(
        api_base: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Result<Self, LlmError> {
        Self::with_name(None, api_base, api_key, model)
    }

    /// 构造 provider 并指定自定义显示名。
    ///
    /// `display_name` 为 `None` 时 `id()` 回退到 `PROVIDER_ID`（`"anthropic"`）。
    ///
    /// # Errors
    /// `reqwest::Client` 初始化失败 → [`LlmError::Network`]
    pub fn with_name(
        display_name: Option<String>,
        api_base: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Result<Self, LlmError> {
        let client = crate::common::shared_http_client()?;
        let key = api_key.into();
        let resolver = if key.is_empty() {
            crate::common::CredentialResolver::from_env()
        } else {
            crate::common::CredentialResolver::static_key(PROVIDER_ID, key)
        };
        Ok(Self {
            display_name,
            api_base: api_base.into(),
            resolver: Arc::new(resolver),
            model: model.into(),
            client,
            tokenizer: Arc::new(ApproxTokenizer),
            supports_vision_override: None,
        })
    }

    /// 显式覆盖多模态图片输入支持声明（优先于内置模型目录）。
    #[must_use]
    pub const fn with_supports_vision(mut self, supports_vision: Option<bool>) -> Self {
        self.supports_vision_override = supports_vision;
        self
    }

    /// 构造 POST 请求体（Anthropic messages 格式，`stream: true`）。
    /// system prompt 放顶层 `system` 字段，不进 messages（见 `design.md` §4.2）。
    // 保留 `&self` 接收者（`unused_self`）： 起 model 取自 `req.params.model`，
    // 改为关联函数会波及多处测试调用点。
    #[allow(clippy::unused_self)]
    fn build_request_body(&self, req: &ChatRequest) -> Value {
        let mut messages =
            coalesce_anthropic_messages(req.messages.iter().map(message_to_anthropic).collect());
        // 对话历史侧增量缓存断点——每 turn 增长的
        // messages 是长会话输入费用大头，仅在 system/tools 打断点时历史每轮
        // 全价重算。在最后一条消息的 content 尾块打第三个断点（上限 4 个内），
        // 下一轮该前缀命中缓存。注意：最后一条 assistant 消息（含 tool_use）
        // 的断点对"追加 tool_result"的增量模式同样有效。
        if let Some(last) = messages.last_mut() {
            let has_blocks = last
                .get("content")
                .is_some_and(|c| c.as_array().is_some_and(|a| !a.is_empty()));
            if has_blocks
                && let Some(arr) = last.get_mut("content").and_then(|c| c.as_array_mut())
                && let Some(last_block) = arr.last_mut()
            {
                //   最后一块是 `tool_result` 时**不放**断点——其内容
                // 每轮随工具输出变化，断点永不命中缓存（浪费一个断点位）。
                // 只对文本/工具调用等稳定前缀打断点。
                let is_tool_result = last_block
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t == "tool_result");
                if !is_tool_result {
                    last_block["cache_control"] = json!({ "type": "ephemeral" });
                }
            }
        }

        // 空 model 回退到 provider 自身配置的默认模型
        let model = if req.params.model.is_empty() {
            &self.model
        } else {
            &req.params.model
        };
        let mut body = json!({
            "model": model,
            "messages": messages,
            "stream": true,
            // max_tokens 计算见 compute_max_tokens
            "max_tokens": compute_max_tokens(
                req.params.max_output_tokens,
                req.params.thinking_budget_tokens,
            ),
        });

        // system prompt 顶层分离：若含瞬态分隔符，将稳定前缀与每轮动态上下文拆分，
        // 仅对稳定前缀块设置 `cache_control: ephemeral`，防止动态提醒击穿整段系统前缀缓存。
        if !req.system.is_empty() {
            let delim = minicoding_core::prompt::EPHEMERAL_SYSTEM_DELIMITER;
            if let Some((stable, ephemeral)) = req.system.split_once(delim) {
                let mut blocks = Vec::with_capacity(2);
                if !stable.is_empty() {
                    blocks.push(json!({
                        "type": "text",
                        "text": stable,
                        "cache_control": { "type": "ephemeral" }
                    }));
                }
                let eph_trimmed = ephemeral.trim();
                if !eph_trimmed.is_empty() {
                    blocks.push(json!({
                        "type": "text",
                        "text": eph_trimmed
                    }));
                }
                if !blocks.is_empty() {
                    body["system"] = Value::Array(blocks);
                }
            } else {
                body["system"] = json!([
                    { "type": "text", "text": req.system,
                      "cache_control": { "type": "ephemeral" } }
                ]);
            }
        }

        if !req.tools.is_empty() {
            // 工具 schema 同样跨 turn 稳定：末位工具打第二个断点
            // （Anthropic 最多 4 个断点；system + tools 尾部两处覆盖最大稳定前缀）
            let mut tools: Vec<Value> = req
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "input_schema": t.input_schema,
                    })
                })
                .collect();
            if let Some(last) = tools.last_mut() {
                last["cache_control"] = json!({ "type": "ephemeral" });
            }
            body["tools"] = Value::Array(tools);
        }

        // Extended thinking：budget_tokens 显式启用；
        // Anthropic 要求 thinking 启用时不得携带 temperature——跳过之。
        if let Some(budget) = req.params.thinking_budget_tokens {
            body["thinking"] = json!({
                "type": "enabled",
                "budget_tokens": budget,
            });
        }

        if req.params.thinking_budget_tokens.is_none()
            && let Some(t) = req.params.temperature
        {
            body["temperature"] = json!(t);
        }
        // thinking 启用时 top_p 同样不可携带（Anthropic 与 temperature 同一约束：
        // thinking 模式下采样参数被拒绝），镜像 temperature 的 gate 逻辑
        if req.params.thinking_budget_tokens.is_none()
            && let Some(t) = req.params.top_p
        {
            body["top_p"] = json!(t);
        }
        if !req.params.stop.is_empty() {
            body["stop_sequences"] = json!(req.params.stop);
        }
        body
    }

    /// 构造鉴权 headers（`x-api-key` + `anthropic-version`；每次请求重解析凭证）。
    fn auth_headers(&self) -> Result<HeaderMap, LlmError> {
        let key = self
            .resolver
            .resolve(PROVIDER_ID)?
            .ok_or(LlmError::NotConfigured)?;
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(
            "anthropic-version",
            HeaderValue::from_static(ANTHROPIC_VERSION),
        );
        headers.insert(
            "x-api-key",
            HeaderValue::from_str(&key)
                .map_err(|e| LlmError::Network(format!("invalid api key: {e}")))?,
        );
        Ok(headers)
    }
}

impl LlmProvider for AnthropicProvider {
    fn id(&self) -> &str {
        self.display_name.as_deref().unwrap_or(PROVIDER_ID)
    }

    fn capabilities(&self) -> Capabilities {
        let catalog = minicoding_core::provider::lookup_model(&self.model);
        Capabilities {
            supports_tool_call: true,
            supports_vision: self
                .supports_vision_override
                .unwrap_or_else(|| catalog.as_ref().is_none_or(|m| m.supports_vision)),
            supports_streaming: true,
            supports_json_mode: false,
            context_window: minicoding_core::provider::resolve_context_window(&self.model, 200_000),
            max_output: catalog.map_or(THINKING_MAX_OUTPUT_LIMIT, |m| m.max_output),
        }
    }

    fn tokenizer(&self) -> Arc<dyn Tokenizer> {
        self.tokenizer.clone()
    }

    fn chat_stream(
        &self,
        mut req: ChatRequest,
    ) -> BoxFuture<'_, Result<BoxStream<'static, Result<Delta, LlmError>>, LlmError>> {
        Box::pin(async move {
            // 统一请求规整：清洗 tool_call_id（Anthropic 字符集约束）并合并相邻同角色消息；
            // 保留已持久化的 `ContentBlock::Thinking`（含 signature），支持 extended thinking + tool_use 多跳交错。
            crate::common::apply_request_transforms(
                &mut req,
                &crate::common::TransformConfig {
                    max_tool_call_id_len: 64,
                    coalesce_same_role: true,
                    strip_reasoning_sampling: false,
                    strip_thinking_blocks: false,
                },
            );
            let body = self.build_request_body(&req);
            let url = format!("{}/v1/messages", self.api_base.trim_end_matches('/'));

            debug!(
                target: "minicoding::provider::anthropic",
                model = %self.model, url = %url, "POST v1/messages stream"
            );

            // 发送/状态检查/行解码统一走 common::stream_runner
            let request = self
                .client
                .post(&url)
                .headers(self.auth_headers()?)
                .json(&body);
            let resp =
                crate::common::stream_runner::send_and_check(request, |status, body, headers| {
                    map_status_error(status, body, retry_after_ms(headers))
                })
                .await?;

            // SSE data payload 按 `type` 分派（流内 `error` 事件映射为 `Err(LlmError)` 供重试/故障转移恢复）
            let sse = crate::common::sse::from_response(resp);
            let delta_stream = crate::common::stream_runner::lines_to_deltas_fallible(
                Box::pin(sse),
                parse_event_fallible,
            );

            Ok(Box::pin(delta_stream) as BoxStream<'static, _>)
        })
    }

    fn count_tokens(&self, messages: &[Message]) -> BoxFuture<'_, usize> {
        let n = self.tokenizer.count_messages(messages);
        Box::pin(async move { n })
    }
}

/// 将 [`Message`] 映射到 Anthropic messages wire format。
///
/// 关键差异：tool 结果在 Anthropic 中是 **user** 角色的 `tool_result` content block
/// （非 `role: tool`）；assistant 工具调用是 `tool_use` content block。
fn message_to_anthropic(m: &Message) -> Value {
    let role = match m.role {
        // Anthropic 无 tool role：tool 结果作为 user 消息的 tool_result block
        Role::System | Role::User | Role::Tool => "user",
        Role::Assistant => "assistant",
    };

    // tool 结果消息：user + tool_result content block
    // C-05：工具结果回灌 LLM 时包裹 `<tool_output>` 边界，防 LLM 把输出当指令执行。
    if m.role == Role::Tool {
        let call_id = crate::common::tool_call_id_of(m).unwrap_or_default();
        let text = extract_text(&m.content);
        let is_error = m
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolResult { is_error: true, .. }));
        let mut block = json!({
            "type": "tool_result",
            "tool_use_id": call_id,
            "content": crate::common::wrap_tool_output(&text),
        });
        if is_error {
            block["is_error"] = json!(true);
        }
        return json!({
            "role": role,
            "content": [block],
        });
    }

    // assistant + tool_calls：先回传带签名的 thinking 块，再附可选 text 与 tool_use blocks
    if m.role == Role::Assistant && !m.tool_calls.is_empty() {
        let mut blocks: Vec<Value> = Vec::new();
        for block in &m.content {
            if let ContentBlock::Thinking {
                thinking,
                signature: Some(sig),
            } = block
                && !sig.is_empty()
            {
                blocks.push(json!({
                    "type": "thinking",
                    "thinking": thinking,
                    "signature": sig,
                }));
            }
        }
        let text = extract_text(&m.content);
        if !text.is_empty() {
            blocks.push(json!({"type": "text", "text": text}));
        }
        for tc in &m.tool_calls {
            blocks.push(json!({
                "type": "tool_use",
                "id": tc.id,
                "name": tc.name,
                "input": tc.input,
            }));
        }
        return json!({"role": role, "content": blocks});
    }

    // 默认 user/assistant：content blocks（含 image，Vision ）
    let blocks = content_to_blocks(&m.content);
    json!({"role": role, "content": blocks})
}

/// 归并相邻同角色消息的 `content` block 数组。
///
/// Anthropic Messages API 要求 `user` / `assistant` 严格交替；并行工具调用产生的
/// 多条 `Role::Tool` 消息均映射为 `role: "user"`，必须合并为单条 user 消息。
fn coalesce_anthropic_messages(raw: Vec<Value>) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::with_capacity(raw.len());
    for msg in raw {
        let same_role = out.last().is_some_and(|prev| {
            prev.get("role").and_then(Value::as_str) == msg.get("role").and_then(Value::as_str)
        });
        if same_role
            && let Some(prev) = out.last_mut()
            && let Some(prev_arr) = prev.get_mut("content").and_then(Value::as_array_mut)
            && let Some(cur_arr) = msg.get("content").and_then(Value::as_array)
        {
            prev_arr.extend(cur_arr.iter().cloned());
        } else {
            out.push(msg);
        }
    }
    out
}

/// 将 [`ContentBlock`] 列表转为 Anthropic content blocks（含 image，Vision ）。
fn content_to_blocks(blocks: &[ContentBlock]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text } => {
                out.push(json!({"type": "text", "text": text}));
            }
            ContentBlock::Image { mime, data } => {
                // Anthropic image：base64 source（Vision ，design.md §4.5）
                out.push(json!({
                    "type": "image",
                    "source": {"type": "base64", "media_type": mime, "data": data},
                }));
            }
            ContentBlock::Thinking {
                thinking,
                signature: Some(sig),
            } if !sig.is_empty() => {
                out.push(json!({
                    "type": "thinking",
                    "thinking": thinking,
                    "signature": sig,
                }));
            }
            // 无签名的 Thinking 块及由上层单独处理的 ToolUse/ToolResult 在此处忽略
            ContentBlock::Thinking { .. }
            | ContentBlock::ToolUse(_)
            | ContentBlock::ToolResult { .. } => {}
        }
    }
    if out.is_empty() {
        out.push(json!({"type": "text", "text": ""}));
    }
    out
}

/// 从 `ContentBlock` 列表提取文本（含 `ToolResult` 内容；忽略 `Image`/`ToolUse`）。
fn extract_text(blocks: &[ContentBlock]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text: t } => parts.push(t.clone()),
            ContentBlock::ToolResult { content, .. } => {
                parts.push(tool_content_to_string(content));
            }
            ContentBlock::ToolUse(_)
            | ContentBlock::Image { .. }
            | ContentBlock::Thinking { .. } => {}
        }
    }
    parts.join("\n")
}

/// 将 [`ToolContent`] 序列化为字符串。
fn tool_content_to_string(content: &ToolContent) -> String {
    match content {
        ToolContent::Text(s) => s.clone(),
        ToolContent::Json(v) => v.to_string(),
        ToolContent::Image { .. } => String::new(),
        ToolContent::Mixed(parts) => parts
            .iter()
            .map(tool_content_to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// HTTP 状态码 → [`LlmError`]（与 `OpenAI` 一致，便于 `RetryProvider` 统一处理）。
fn map_status_error(status: u16, body: String, retry_after_ms: Option<u64>) -> LlmError {
    match status {
        429 => LlmError::RateLimited { retry_after_ms },
        // 401/403 结构化为 AuthInvalid；
        // 400 + `prompt is too long` 识别为上下文超长
        401 | 403 => LlmError::AuthInvalid(body),
        s if (500..600).contains(&s) => LlmError::Server { status: s, body },
        s if s == 400 && body.contains("prompt is too long") => LlmError::ContextLength(body),
        s => LlmError::Client { status: s, body },
    }
}

/// 从限流响应头解析重试毫秒数（支持 `retry-after-ms`、`Retry-After` 秒/浮点/HTTP-Date 与 `x-ratelimit-reset-*`）。
fn retry_after_ms(headers: &HeaderMap) -> Option<u64> {
    crate::common::parse_retry_after_ms(headers)
}

/// 解析 Anthropic 事件 JSON，按 `type` 字段分派，返回零到多个 [`Delta`]。
///
/// 事件类型（见 `design.md` §4.3）：
/// - `message_start`：含 `usage.input_tokens` → `Delta::Usage`
/// - `content_block_start`：`tool_use` block → `Delta::ToolCall`（id/name）
/// - `content_block_delta`：`text_delta` → `Delta::Text`；`input_json_delta` → `Delta::ToolCall`（args 分片）
/// - `message_delta`：`stop_reason` → `Delta::Stop`；`usage.output_tokens` → `Delta::Usage`
/// - `message_stop`/`ping`：跳过（流自然结束）
fn parse_event(event: &Value) -> Vec<Delta> {
    let mut deltas = Vec::new();
    let ty = event.get("type").and_then(Value::as_str).unwrap_or("");

    match ty {
        "message_start" => {
            if let Some(usage) = event.get("message").and_then(|m| m.get("usage")) {
                deltas.push(Delta::Usage(parse_usage(usage)));
            }
        }
        "content_block_start" => {
            // tool_use block 开始：产出 id/name（args 后续由 input_json_delta 分片）
            if let Some(block) = event.get("content_block")
                && block.get("type").and_then(Value::as_str) == Some("tool_use")
            {
                let index = u32_from_json(event.get("index"));
                let id = block.get("id").and_then(Value::as_str).map(String::from);
                let name = block.get("name").and_then(Value::as_str).map(String::from);
                deltas.push(Delta::ToolCall(ToolCallDelta {
                    index,
                    id,
                    name,
                    args_chunk: None,
                }));
            }
        }
        "content_block_delta" => {
            let index = u32_from_json(event.get("index"));
            if let Some(delta) = event.get("delta") {
                let dtype = delta.get("type").and_then(Value::as_str).unwrap_or("");
                match dtype {
                    "text_delta" => {
                        if let Some(text) = delta.get("text").and_then(Value::as_str) {
                            deltas.push(Delta::Text(text.to_string()));
                        }
                    }
                    // 思考块增量（extended thinking，见 docs/design.md 提供商适配）
                    "thinking_delta" => {
                        if let Some(text) = delta.get("thinking").and_then(Value::as_str) {
                            deltas.push(Delta::Reasoning(text.to_string()));
                        }
                    }
                    // 思考块签名增量（随 assistant 消息持久化，供多跳工具调用回传）
                    "signature_delta" => {
                        if let Some(sig) = delta.get("signature").and_then(Value::as_str) {
                            deltas.push(Delta::ThinkingSignature(sig.to_string()));
                        }
                    }
                    "input_json_delta" => {
                        // 工具调用入参分片（partial_json），与 OpenAI 的 args_chunk 对齐
                        let partial = delta
                            .get("partial_json")
                            .and_then(Value::as_str)
                            .map(String::from);
                        deltas.push(Delta::ToolCall(ToolCallDelta {
                            index,
                            id: None,
                            name: None,
                            args_chunk: partial,
                        }));
                    }
                    _ => {}
                }
            }
        }
        "message_delta" => {
            // stop_reason + 累计 output_tokens
            if let Some(d) = event.get("delta")
                && let Some(reason) = d.get("stop_reason").and_then(Value::as_str)
                && !reason.is_empty()
            {
                deltas.push(Delta::Stop(map_stop_reason(reason)));
            }
            if let Some(usage) = event.get("usage") {
                deltas.push(Delta::Usage(parse_usage(usage)));
            }
        }
        // message_stop / ping / content_block_stop：不产出 delta
        _ => {}
    }

    deltas
}

/// 可报错的 Anthropic SSE 事件解析器：将流内 `{"type": "error", ...}` 映射为结构化 `LlmError`。
fn parse_event_fallible(event: &Value) -> Vec<Result<Delta, LlmError>> {
    if event.get("type").and_then(Value::as_str) == Some("error") {
        let err_obj = event.get("error");
        let err_type = err_obj
            .and_then(|e| e.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("api_error");
        let message = err_obj
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("anthropic stream error")
            .to_string();
        let mapped = match err_type {
            "rate_limit_error" | "overloaded_error" => LlmError::RateLimited {
                retry_after_ms: None,
            },
            "authentication_error" | "permission_error" => LlmError::AuthInvalid(message),
            "invalid_request_error" if message.contains("prompt is too long") => {
                LlmError::ContextLength(message)
            }
            _ => LlmError::Server {
                status: 500,
                body: format!("{err_type}: {message}"),
            },
        };
        return vec![Err(mapped)];
    }
    parse_event(event).into_iter().map(Ok).collect()
}

/// 解析 Anthropic `usage` 对象为 [`Usage`]（统一总输入口径）。
///
/// Anthropic 的 `usage.input_tokens` 仅统计**未命中缓存**的尾部输入 token，
/// `cache_read_input_tokens` 与 `cache_creation_input_tokens` 单独上报；
/// 此处自动折算 `input_tokens = raw_input + cache_read + cache_write`，与 `OpenAI` /
/// Responses API 及 `ContextManager::calibrate` / `SessionCostStats` 保持同一口径。
fn parse_usage(usage: &Value) -> Usage {
    let raw_input = usize_from_json(usage.get("input_tokens"));
    let cache_read = usize_from_option_opt(usage.get("cache_read_input_tokens"));
    let cache_write = usize_from_option_opt(usage.get("cache_creation_input_tokens"));
    let total_input = raw_input
        .saturating_add(cache_read.unwrap_or(0))
        .saturating_add(cache_write.unwrap_or(0));
    Usage {
        input_tokens: total_input,
        output_tokens: usize_from_json(usage.get("output_tokens")),
        cache_read,
        cache_write,
    }
}

/// 从 JSON number 取 `u32`，超界或缺失时返回 0。
fn u32_from_json(v: Option<&Value>) -> u32 {
    v.and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .unwrap_or(0)
}

/// 从 JSON number 取 `usize`，超界或缺失时返回 0。
fn usize_from_json(v: Option<&Value>) -> usize {
    v.and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(0)
}

/// 从 `&Value` 取 `usize`，缺失返回 `None`（用于可选 cache 字段）。
fn usize_from_option_opt(v: Option<&Value>) -> Option<usize> {
    v.and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
}

/// Anthropic 能力声明的输出上限（8192 → 32768
/// ——Claude 3.7+/4 系支持 32K-64K 输出，旧 clamp 会静默压低用户配置；
/// 32K 为跨模型安全上限，超出部分仍会被 API 以 400 拒绝并结构化报错）。
const MAX_OUTPUT_LIMIT: usize = 32_768;

/// thinking 路径的输出上限。
///
/// Claude thinking 模型（3.7+）实际支持最高 64K 输出 token——此前沿用
/// `MAX_OUTPUT_LIMIT`(8192) clamp，budget ≥ 8192 时产出 `max_tokens ≤
/// budget_tokens`，违反 API "输出预算必须大于思考预算"约束直接 400。
const THINKING_MAX_OUTPUT_LIMIT: usize = 64_000;

/// 计算 Anthropic `max_tokens` 请求值。
///
/// - 未启用 thinking：用户配置值，缺省 4096（维持原行为），clamp 到 8192；
/// - 启用 thinking：输出预算必须**大于** `budget_tokens`（API 约束），取
///   `budget + max(用户配置或缺省值, 1024)`——此前仅 `budget + 1`，正文输出
///   余量趋近于零；上限用 [`THINKING_MAX_OUTPUT_LIMIT`]（64K），且保证结果
///   至少 `budget + 1`（clamp 后仍须满足严格大于，否则请求必 400）。
#[must_use]
fn compute_max_tokens(max_output_tokens: Option<usize>, thinking_budget: Option<u32>) -> usize {
    const DEFAULT_MAX_TOKENS: usize = 4_096;
    const THINKING_MIN_HEADROOM: usize = 1_024;
    match thinking_budget {
        // 用户显式 `Some(0)` 时此前产出 `max_tokens: 0` 直接
        // 400——`max(1)` 保证最小合法值（0 通常表示"不限制"的误传）。
        None => max_output_tokens
            .unwrap_or(DEFAULT_MAX_TOKENS)
            .clamp(1, MAX_OUTPUT_LIMIT),
        Some(budget) => {
            let headroom = max_output_tokens
                .unwrap_or(DEFAULT_MAX_TOKENS)
                .max(THINKING_MIN_HEADROOM);
            // u32 在 64 位平台必能装入 usize；转换失败（16 位平台）按 0 兜底
            let raw = usize::try_from(budget)
                .unwrap_or_default()
                .saturating_add(headroom);
            // clamp 到 thinking 上限后仍必须严格大于 budget（API 约束）
            let clamped = raw.min(THINKING_MAX_OUTPUT_LIMIT);
            let budget_usize = usize::try_from(budget).unwrap_or_default();
            clamped.max(budget_usize.saturating_add(1))
        }
    }
}

/// Anthropic `stop_reason` → [`StopReason`]。
fn map_stop_reason(reason: &str) -> StopReason {
    match reason {
        "end_turn" => StopReason::EndTurn,
        "max_tokens" => StopReason::MaxTokens,
        "tool_use" => StopReason::ToolUse,
        // stop_sequence 与未知值统一映射为 Stopped（Anthropic 文档未定义其它取值）
        _ => StopReason::Stopped,
    }
}

/// 近似分词器（Anthropic 未公开分词器，`design.md` §4.4）。
///
/// 估算策略：CJK 字符按 1 token/字计权，非 BMP 字符按 4 token/个计权，
/// `\uXXXX` JSON 转义序列按解码字符计数，其余字符按 4 字符 ≈ 1 token。
#[derive(Debug, Default)]
pub struct ApproxTokenizer;

impl ApproxTokenizer {
    /// 单文本 token 估算。
    fn count_str(text: &str) -> usize {
        let mut cjk = 0usize;
        let mut emoji = 0usize;
        let mut other = 0usize;
        let mut rest = text;
        while !rest.is_empty() {
            // `\uXXXX` 转义序列：解码后按实际字符类别计数
            if let Some(after) = rest.strip_prefix("\\u") {
                let hex: String = after.chars().take(4).collect();
                if hex.len() == 4
                    && hex.chars().all(|c| c.is_ascii_hexdigit())
                    && let Ok(code) = u32::from_str_radix(&hex, 16)
                {
                    let decoded = char::from_u32(code).unwrap_or('\u{FFFD}');
                    if is_cjk_char(decoded) {
                        cjk += 1;
                    } else if code >= 0x10000 {
                        emoji += 1;
                    } else {
                        other += 1;
                    }
                    rest = &after[4..];
                    continue;
                }
            }
            let c = rest.chars().next().unwrap_or_default();
            if is_cjk_char(c) {
                cjk += 1;
            } else if u32::from(c) >= 0x10000 {
                // 非 BMP（emoji/补充平面）：保守 4 token/个
                emoji += 1;
            } else {
                other += 1;
            }
            rest = &rest[c.len_utf8()..];
        }
        cjk + emoji * 4 + other.div_ceil(4)
    }
}

/// 判断字符是否为 CJK（中日韩表意文字/假名/谚文/CJK 标点/全角形式）。
///
/// 覆盖常用区间即可——token 估算用途，不追求 Unicode 全集；
/// std 无 `char::is_cjk`，手写区间避免引入 `unicode-script` 类重依赖。
fn is_cjk_char(c: char) -> bool {
    matches!(c as u32,
        0x3000..=0x303F     // CJK 符号与标点
        | 0x3040..=0x30FF   // 平假名/片假名
        | 0x3400..=0x4DBF   // 表意文字扩展 A
        | 0x4E00..=0x9FFF   // CJK 统一表意文字基本区
        | 0xAC00..=0xD7AF   // 谚文音节
        | 0xF900..=0xFAFF   // CJK 兼容表意文字
        | 0xFF00..=0xFFEF   // 全角形式
        | 0x20000..=0x2FA1F // 表意文字扩展 B–F
    )
}

impl Tokenizer for ApproxTokenizer {
    fn count(&self, text: &str) -> usize {
        Self::count_str(text)
    }
    fn count_messages(&self, msgs: &[Message]) -> usize {
        msgs.iter()
            .map(|m| {
                // Include message framing overhead (+4) and full serialized tool_calls/tool_results.
                4 + Self::count_str(&m.full_text())
            })
            .sum()
    }
    fn id(&self) -> &'static str {
        "anthropic-approx"
    }
}

#[cfg(test)]
#[path = "anthropic_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "anthropic_stream_tests.rs"]
mod stream_tests;
