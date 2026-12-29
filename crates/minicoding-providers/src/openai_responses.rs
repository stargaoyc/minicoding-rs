//! 原生 `OpenAI` Responses API (`/v1/responses`) Provider。
//!
//! 面向 GPT-5 / o3 / o4 / Codex 等现代推理与编码模型：
//! - 使用 `/v1/responses` 端点与 `instructions` + `input`（`message` / `function_call` / `function_call_output`）格式；
//! - 原生支持多模态 `input_image`、会话级 `prompt_cache_key` 与 `truncation: "auto"` 服务端压缩；
//! - [`LlmProvider::supports_remote_compaction`] 返回 `true`；
//! - 流式解析 `response.output_text.delta`、`response.reasoning_summary_text.delta`、
//!   `response.output_item.added`、`response.function_call_arguments.delta` 与 `response.completed`。

use futures::StreamExt;
use minicoding_core::model::{ContentBlock, LlmError, Message, Role, StopReason, ToolContent};
use minicoding_core::provider::{
    BoxFuture, BoxStream, Capabilities, ChatRequest, Delta, LlmProvider, Tokenizer, ToolCallDelta,
    Usage,
};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use tracing::debug;

use crate::tokenizer::TiktokenTokenizer;

/// Responses API Provider 标识。
pub const PROVIDER_ID: &str = "openai-responses";

/// 原生 `OpenAI` Responses API Provider。
pub struct OpenAiResponsesProvider {
    display_name: Option<String>,
    api_base: String,
    resolver: Arc<crate::common::CredentialResolver>,
    model: String,
    client: reqwest::Client,
    tokenizer: Arc<TiktokenTokenizer>,
    /// 显式多模态覆盖（来自 `[provider] supports_vision = true|false`），优先于内置模型目录。
    supports_vision_override: Option<bool>,
}

impl std::fmt::Debug for OpenAiResponsesProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAiResponsesProvider")
            .field("display_name", &self.display_name)
            .field("api_base", &self.api_base)
            .field("model", &self.model)
            .field("tokenizer", &self.tokenizer.kind())
            .finish_non_exhaustive()
    }
}

impl OpenAiResponsesProvider {
    /// 构造默认显示名（`"openai-responses"`）的 Responses API Provider。
    ///
    /// # Errors
    /// HTTP 客户端或分词器初始化失败时返回 `LlmError`。
    pub fn new(
        api_base: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Result<Self, LlmError> {
        Self::with_name(None, api_base, api_key, model)
    }

    /// 构造带自定义显示名的 Responses API Provider。
    ///
    /// # Errors
    /// HTTP 客户端或分词器初始化失败时返回 `LlmError`。
    pub fn with_name(
        display_name: Option<String>,
        api_base: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Result<Self, LlmError> {
        let model_str = model.into();
        let api_base_str = api_base.into();
        let tokenizer = TiktokenTokenizer::new_for_model(&model_str).map_err(LlmError::Parse)?;
        let client = crate::common::shared_http_client()?;
        let key = api_key.into();
        let resolver = if key.is_empty() {
            if crate::common::is_loopback_api_base(&api_base_str) {
                crate::common::CredentialResolver::new(
                    crate::common::credential::DEFAULT_TTL,
                    Arc::new(|_| Ok(None)),
                )
            } else {
                crate::common::CredentialResolver::from_env()
            }
        } else {
            crate::common::CredentialResolver::static_key("openai", key)
        };
        Ok(Self {
            display_name,
            api_base: api_base_str,
            resolver: Arc::new(resolver),
            model: model_str,
            client,
            tokenizer: Arc::new(tokenizer),
            supports_vision_override: None,
        })
    }

    /// 显式覆盖多模态图片输入支持声明（适配目录未收录的自定义兼容网关模型）。
    #[must_use]
    pub const fn with_supports_vision(mut self, supports_vision: Option<bool>) -> Self {
        self.supports_vision_override = supports_vision;
        self
    }

    /// 构造 `/v1/responses` POST 请求体。
    #[must_use]
    pub fn build_request_body(&self, req: &ChatRequest) -> Value {
        let model = if req.params.model.is_empty() {
            &self.model
        } else {
            &req.params.model
        };
        let supports_vision = self.supports_vision_override.unwrap_or_else(|| {
            minicoding_core::provider::lookup_model(model).is_some_and(|m| m.supports_vision)
        });

        let mut input_items: Vec<Value> = Vec::with_capacity(req.messages.len());
        for m in &req.messages {
            append_message_items(m, supports_vision, &mut input_items);
        }

        let mut body = json!({
            "model": model,
            "input": input_items,
            "stream": true,
            "store": false,
            "truncation": "auto",
        });

        if !req.system.is_empty() {
            let clean_sys = req
                .system
                .replace(minicoding_core::prompt::EPHEMERAL_SYSTEM_DELIMITER, "\n\n");
            body["instructions"] = json!(clean_sys);
        }
        if let Some(key) = &req.params.cache_key {
            body["prompt_cache_key"] = json!(key);
        }
        if !req.tools.is_empty() {
            let tools: Vec<Value> = req
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.input_schema,
                    })
                })
                .collect();
            body["tools"] = Value::Array(tools);
        }
        if let Some(m) = req.params.max_output_tokens {
            body["max_output_tokens"] = json!(m);
        }
        let is_reasoning = crate::common::is_reasoning_model_name(model);
        if is_reasoning {
            body["reasoning"] = json!({ "summary": "auto" });
        } else {
            if let Some(t) = req.params.temperature {
                body["temperature"] = json!(t);
            }
            if let Some(t) = req.params.top_p {
                body["top_p"] = json!(t);
            }
        }
        body
    }

    fn auth_headers(&self) -> Result<HeaderMap, LlmError> {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        match self.resolver.resolve("openai")? {
            Some(key) if !key.is_empty() => {
                let bearer = format!("Bearer {key}");
                headers.insert(
                    AUTHORIZATION,
                    HeaderValue::from_str(&bearer)
                        .map_err(|e| LlmError::Network(format!("invalid api key: {e}")))?,
                );
            }
            _ if crate::common::is_loopback_api_base(&self.api_base) => {}
            _ => return Err(LlmError::NotConfigured),
        }
        Ok(headers)
    }
}

impl LlmProvider for OpenAiResponsesProvider {
    fn id(&self) -> &str {
        self.display_name.as_deref().unwrap_or(PROVIDER_ID)
    }

    fn capabilities(&self) -> Capabilities {
        let catalog = minicoding_core::provider::lookup_model(&self.model);
        Capabilities {
            supports_tool_call: true,
            supports_vision: self
                .supports_vision_override
                .unwrap_or_else(|| catalog.as_ref().is_some_and(|m| m.supports_vision)),
            supports_streaming: true,
            supports_json_mode: true,
            context_window: minicoding_core::provider::resolve_context_window(&self.model, 128_000),
            max_output: catalog.map_or(16_384, |m| m.max_output),
        }
    }

    fn tokenizer(&self) -> Arc<dyn Tokenizer> {
        self.tokenizer.clone()
    }

    fn supports_remote_compaction(&self) -> bool {
        true
    }

    fn chat_stream(
        &self,
        mut req: ChatRequest,
    ) -> BoxFuture<'_, Result<BoxStream<'static, Result<Delta, LlmError>>, LlmError>> {
        Box::pin(async move {
            crate::common::apply_request_transforms(
                &mut req,
                &crate::common::TransformConfig {
                    max_tool_call_id_len: 40,
                    coalesce_same_role: false,
                    strip_reasoning_sampling: true,
                    strip_thinking_blocks: true,
                },
            );
            let body = self.build_request_body(&req);
            let base = self.api_base.trim_end_matches('/');
            let url = if base.is_empty() {
                "https://api.openai.com/v1/responses".to_string()
            } else {
                format!("{base}/responses")
            };

            debug!(
                target: "minicoding::provider::openai_responses",
                model = %self.model,
                url = %url,
                "POST /responses stream"
            );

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

            let sse = crate::common::sse::from_response(resp);
            let filtered = sse.filter(|ev| {
                let keep = !matches!(ev, Ok(data) if data == "[DONE]");
                std::future::ready(keep)
            });
            let mut parser = ResponsesSseParser::default();
            let delta_stream = crate::common::stream_runner::lines_to_deltas_fallible(
                Box::pin(filtered),
                move |event| parser.parse_fallible(event),
            );

            Ok(Box::pin(delta_stream) as BoxStream<'static, _>)
        })
    }

    fn count_tokens(&self, messages: &[Message]) -> BoxFuture<'_, usize> {
        let n = self.tokenizer.count_messages(messages);
        Box::pin(async move { n })
    }
}

fn append_message_items(m: &Message, supports_vision: bool, out: &mut Vec<Value>) {
    match m.role {
        Role::Tool => {
            let call_id = crate::common::tool_call_id_of(m).unwrap_or_default();
            let text = extract_text(&m.content);
            out.push(json!({
                "type": "function_call_output",
                "call_id": call_id,
                "output": crate::common::wrap_tool_output(&text),
            }));
        }
        Role::Assistant => {
            let text = extract_text(&m.content);
            if !text.is_empty() {
                out.push(json!({
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": text }],
                }));
            }
            for tc in &m.tool_calls {
                out.push(json!({
                    "type": "function_call",
                    "call_id": tc.id,
                    "name": tc.name,
                    "arguments": tc.input.to_string(),
                }));
            }
        }
        Role::User | Role::System => {
            let role = if m.role == Role::System {
                "developer"
            } else {
                "user"
            };
            let mut parts: Vec<Value> = Vec::new();
            for block in &m.content {
                match block {
                    ContentBlock::Text { text } => {
                        if !text.is_empty() {
                            parts.push(json!({ "type": "input_text", "text": text }));
                        }
                    }
                    ContentBlock::Image { mime, data } => {
                        if supports_vision {
                            parts.push(json!({
                                "type": "input_image",
                                "image_url": format!("data:{mime};base64,{data}"),
                            }));
                        } else {
                            parts.push(json!({
                                "type": "input_text",
                                "text": "[image omitted: 当前模型通道不支持图片输入]",
                            }));
                        }
                    }
                    ContentBlock::ToolResult { content, .. } => {
                        parts.push(json!({
                            "type": "input_text",
                            "text": tool_content_to_string(content),
                        }));
                    }
                    ContentBlock::ToolUse(_) | ContentBlock::Thinking { .. } => {}
                }
            }
            if !parts.is_empty() {
                out.push(json!({
                    "type": "message",
                    "role": role,
                    "content": parts,
                }));
            }
        }
    }
}

/// 有状态 Responses API SSE 事件解析器（跟踪 `item_id -> tool_call index`、参数分片状态与 refusal 状态）。
#[derive(Default)]
struct ResponsesSseParser {
    next_tool_index: u32,
    item_to_index: HashMap<String, u32>,
    saw_args_for_index: std::collections::HashSet<u32>,
    saw_tool_calls: bool,
    saw_refusal: bool,
    refusal_emitted: bool,
    refusal_buf: String,
}

impl ResponsesSseParser {
    /// 可报错解析器：将 `response.failed` / `error` SSE 事件映射为结构化 `LlmError`，
    /// 供 `RetryProvider` / `FallbackProvider` / `force_compress` 感知并恢复。
    fn parse_fallible(&mut self, event: &Value) -> Vec<Result<Delta, LlmError>> {
        let ty = event.get("type").and_then(Value::as_str).unwrap_or("");
        if ty == "response.failed" || ty == "error" {
            let err_obj = event
                .get("response")
                .and_then(|r| r.get("error"))
                .or_else(|| event.get("error"))
                .unwrap_or(event);
            let code = err_obj
                .get("code")
                .or_else(|| err_obj.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let msg = err_obj
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("responses stream failed")
                .to_string();
            let lower_code = code.to_ascii_lowercase();
            let lower_msg = msg.to_ascii_lowercase();
            let mapped = if crate::common::is_context_length_error_body(code)
                || crate::common::is_context_length_error_body(&msg)
            {
                LlmError::ContextLength(msg)
            } else if lower_code.contains("rate_limit") || lower_msg.contains("rate limit") {
                LlmError::RateLimited {
                    retry_after_ms: None,
                }
            } else {
                LlmError::Server {
                    status: 500,
                    body: if code.is_empty() {
                        msg
                    } else {
                        format!("{code}: {msg}")
                    },
                }
            };
            return vec![Err(mapped)];
        }
        self.parse(event).into_iter().map(Ok).collect()
    }

    fn fallback_refusal_reason(&self) -> String {
        if self.refusal_buf.is_empty() {
            "content_filter".to_string()
        } else {
            self.refusal_buf.clone()
        }
    }

    fn parse_output_item_added(&mut self, item: &Value, deltas: &mut Vec<Delta>) {
        if item.get("type").and_then(Value::as_str) != Some("function_call") {
            return;
        }
        let idx = self.next_tool_index;
        self.next_tool_index = self.next_tool_index.saturating_add(1);
        self.saw_tool_calls = true;
        if let Some(item_id) = item.get("id").and_then(Value::as_str) {
            self.item_to_index.insert(item_id.to_string(), idx);
        }
        let call_id = item
            .get("call_id")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .map(String::from);
        let name = item.get("name").and_then(Value::as_str).map(String::from);
        let args_chunk = item
            .get("arguments")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from);
        if args_chunk.is_some() {
            self.saw_args_for_index.insert(idx);
        }
        deltas.push(Delta::ToolCall(ToolCallDelta {
            index: idx,
            id: call_id,
            name,
            args_chunk,
        }));
    }

    /// 兼容仅在 `function_call_arguments.done` 或 `output_item.done` 携带完整参数的网关；
    /// 若该索引此前已收到过分片则跳过，避免重复拼接破坏 JSON。
    fn emit_done_arguments_if_missing(
        &mut self,
        item_id: Option<&str>,
        args_opt: Option<&str>,
        deltas: &mut Vec<Delta>,
    ) {
        let Some(args) = args_opt.filter(|s| !s.is_empty()) else {
            return;
        };
        let idx = item_id
            .and_then(|id| self.item_to_index.get(id).copied())
            .unwrap_or_else(|| self.next_tool_index.saturating_sub(1));
        if self.saw_args_for_index.insert(idx) {
            self.saw_tool_calls = true;
            deltas.push(Delta::ToolCall(ToolCallDelta {
                index: idx,
                id: None,
                name: None,
                args_chunk: Some(args.to_string()),
            }));
        }
    }

    fn parse_terminal_event(&mut self, ty: &str, resp: &Value, deltas: &mut Vec<Delta>) {
        if let Some(usage) = resp.get("usage") {
            deltas.push(Delta::Usage(parse_responses_usage(usage)));
        }
        if self.refusal_emitted {
            return;
        }
        let incomplete_reason = resp
            .get("incomplete_details")
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str);
        let stop = if self.saw_refusal || incomplete_reason == Some("content_filter") {
            self.refusal_emitted = true;
            StopReason::Filtered {
                reason: self.fallback_refusal_reason(),
            }
        } else if ty == "response.incomplete" {
            StopReason::MaxTokens
        } else if self.saw_tool_calls {
            StopReason::ToolUse
        } else {
            StopReason::EndTurn
        };
        deltas.push(Delta::Stop(stop));
    }

    fn parse(&mut self, event: &Value) -> Vec<Delta> {
        let mut deltas = Vec::new();
        let ty = event.get("type").and_then(Value::as_str).unwrap_or("");
        match ty {
            "response.output_text.delta" => {
                if let Some(text) = event.get("delta").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    deltas.push(Delta::Text(text.to_string()));
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(text) = event.get("delta").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    deltas.push(Delta::Reasoning(text.to_string()));
                }
            }
            "response.refusal.delta" => {
                if let Some(text) = event.get("delta").and_then(Value::as_str)
                    && !text.is_empty()
                {
                    self.saw_refusal = true;
                    self.refusal_buf.push_str(text);
                }
            }
            "response.refusal.done" => {
                let reason = event
                    .get("refusal")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map_or_else(|| self.fallback_refusal_reason(), String::from);
                self.saw_refusal = true;
                if !self.refusal_emitted {
                    self.refusal_emitted = true;
                    deltas.push(Delta::Stop(StopReason::Filtered { reason }));
                }
            }
            "response.output_item.added" => {
                if let Some(item) = event.get("item") {
                    self.parse_output_item_added(item, &mut deltas);
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(chunk) = event.get("delta").and_then(Value::as_str) {
                    let idx = event
                        .get("item_id")
                        .and_then(Value::as_str)
                        .and_then(|id| self.item_to_index.get(id).copied())
                        .unwrap_or_else(|| self.next_tool_index.saturating_sub(1));
                    self.saw_tool_calls = true;
                    if !chunk.is_empty() {
                        self.saw_args_for_index.insert(idx);
                    }
                    deltas.push(Delta::ToolCall(ToolCallDelta {
                        index: idx,
                        id: None,
                        name: None,
                        args_chunk: Some(chunk.to_string()),
                    }));
                }
            }
            "response.function_call_arguments.done" => {
                self.emit_done_arguments_if_missing(
                    event.get("item_id").and_then(Value::as_str),
                    event.get("arguments").and_then(Value::as_str),
                    &mut deltas,
                );
            }
            "response.output_item.done" => {
                if let Some(item) = event.get("item")
                    && item.get("type").and_then(Value::as_str) == Some("function_call")
                {
                    self.emit_done_arguments_if_missing(
                        item.get("id").and_then(Value::as_str),
                        item.get("arguments").and_then(Value::as_str),
                        &mut deltas,
                    );
                }
            }
            "response.completed" | "response.incomplete" => {
                if let Some(resp) = event.get("response") {
                    self.parse_terminal_event(ty, resp, &mut deltas);
                }
            }
            _ => {}
        }
        deltas
    }
}

fn parse_responses_usage(usage: &Value) -> Usage {
    let input_tokens = usize_from_json(usage.get("input_tokens"));
    let output_tokens = usize_from_json(usage.get("output_tokens"));
    let cache_read = usage
        .get("input_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok());
    Usage {
        input_tokens,
        output_tokens,
        cache_read,
        cache_write: None,
    }
}

fn usize_from_json(v: Option<&Value>) -> usize {
    v.and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(0)
}

fn extract_text(blocks: &[ContentBlock]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text } => parts.push(text.clone()),
            ContentBlock::ToolResult { content, .. } => parts.push(tool_content_to_string(content)),
            ContentBlock::Image { .. }
            | ContentBlock::ToolUse(_)
            | ContentBlock::Thinking { .. } => {}
        }
    }
    parts.join("\n")
}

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

fn map_status_error(status: u16, body: String, retry_after_ms: Option<u64>) -> LlmError {
    match status {
        429 => LlmError::RateLimited { retry_after_ms },
        401 | 403 => LlmError::AuthInvalid(body),
        s if (500..600).contains(&s) => LlmError::Server { status: s, body },
        400 if crate::common::is_context_length_error_body(&body) => LlmError::ContextLength(body),
        s => LlmError::Client { status: s, body },
    }
}

fn retry_after_ms(headers: &HeaderMap) -> Option<u64> {
    crate::common::parse_retry_after_ms(headers)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use minicoding_core::model::{ToolCall, ToolSchema};
    use minicoding_core::provider::GenerationParams;

    #[test]
    fn responses_body_maps_instructions_tools_and_function_items() {
        let provider =
            OpenAiResponsesProvider::new("https://api.openai.com/v1", "sk-test", "gpt-5")
                .expect("init");
        assert!(provider.supports_remote_compaction());

        let mut asst = Message::assistant_text("checking");
        asst.tool_calls.push(ToolCall {
            id: "call_1".into(),
            name: "fs.read".into(),
            input: json!({"path": "Cargo.toml"}),
        });
        let mut tool = Message::user_text("ok");
        tool.role = Role::Tool;
        tool.tool_call_id = Some("call_1".into());

        let req = ChatRequest {
            system: "be concise".into(),
            messages: vec![Message::user_text("hi"), asst, tool],
            tools: vec![ToolSchema {
                name: "fs.read".into(),
                description: "read".into(),
                input_schema: json!({"type": "object"}),
            }],
            params: GenerationParams {
                model: "gpt-5".into(),
                temperature: Some(0.7),
                top_p: None,
                max_output_tokens: Some(1024),
                stop: Vec::new(),
                seed: None,
                thinking_budget_tokens: None,
                cache_key: Some("sess-1".into()),
            },
        };
        let body = provider.build_request_body(&req);
        assert_eq!(body["instructions"], "be concise");
        assert_eq!(body["prompt_cache_key"], "sess-1");
        assert_eq!(body["truncation"], "auto");
        assert_eq!(body["tools"][0]["name"], "fs.read");
        assert!(body.get("temperature").is_none());
        let input = body["input"].as_array().expect("input array");
        assert!(input.iter().any(|i| i["type"] == "function_call"));
        assert!(input.iter().any(|i| i["type"] == "function_call_output"));
    }

    #[test]
    fn responses_sse_parser_handles_text_reasoning_tool_and_usage() {
        let mut parser = ResponsesSseParser::default();

        let d1 = parser.parse(&json!({
            "type": "response.reasoning_summary_text.delta",
            "delta": "thinking..."
        }));
        assert!(matches!(&d1[0], Delta::Reasoning(t) if t == "thinking..."));

        let d2 = parser.parse(&json!({
            "type": "response.output_text.delta",
            "delta": "hello"
        }));
        assert!(matches!(&d2[0], Delta::Text(t) if t == "hello"));

        let d3 = parser.parse(&json!({
            "type": "response.output_item.added",
            "item": { "type": "function_call", "id": "fc_1", "call_id": "call_9", "name": "fs.read" }
        }));
        assert!(
            matches!(&d3[0], Delta::ToolCall(tc) if tc.index == 0 && tc.id.as_deref() == Some("call_9"))
        );

        let d4 = parser.parse(&json!({
            "type": "response.function_call_arguments.delta",
            "item_id": "fc_1",
            "delta": "{\"path\":\"a.rs\"}"
        }));
        assert!(
            matches!(&d4[0], Delta::ToolCall(tc) if tc.index == 0 && tc.args_chunk.as_deref() == Some("{\"path\":\"a.rs\"}"))
        );

        let d5 = parser.parse(&json!({
            "type": "response.completed",
            "response": {
                "usage": {
                    "input_tokens": 100,
                    "output_tokens": 25,
                    "input_tokens_details": { "cached_tokens": 80 }
                }
            }
        }));
        assert!(
            matches!(&d5[0], Delta::Usage(u) if u.input_tokens == 100 && u.cache_read == Some(80))
        );
        assert!(matches!(&d5[1], Delta::Stop(StopReason::ToolUse)));

        let failed = parser.parse_fallible(&json!({
            "type": "response.failed",
            "response": {
                "error": { "code": "context_length_exceeded", "message": "context_length exceeded" }
            }
        }));
        assert!(matches!(
            failed.as_slice(),
            [Err(LlmError::ContextLength(_))]
        ));

        let rate_err = parser.parse_fallible(&json!({
            "type": "error",
            "error": { "code": "rate_limit_exceeded", "message": "too many requests" }
        }));
        assert!(matches!(
            rate_err.as_slice(),
            [Err(LlmError::RateLimited { .. })]
        ));
    }

    #[test]
    fn responses_sse_parser_handles_refusal_content_filter_and_inline_args() {
        let mut p1 = ResponsesSseParser::default();
        assert!(
            p1.parse(&json!({ "type": "response.refusal.delta", "delta": "cannot comply" }))
                .is_empty()
        );
        let done =
            p1.parse(&json!({ "type": "response.refusal.done", "refusal": "cannot comply" }));
        assert!(matches!(
            done.as_slice(),
            [Delta::Stop(StopReason::Filtered { reason })] if reason == "cannot comply"
        ));
        // Completed after refusal must not emit a second conflicting Stop
        let after = p1.parse(&json!({ "type": "response.completed", "response": {} }));
        assert!(after.is_empty());

        let mut p2 = ResponsesSseParser::default();
        let filtered_incomplete = p2.parse(&json!({
            "type": "response.incomplete",
            "response": { "incomplete_details": { "reason": "content_filter" } }
        }));
        assert!(matches!(
            filtered_incomplete.as_slice(),
            [Delta::Stop(StopReason::Filtered { reason })] if reason == "content_filter"
        ));

        let mut p3 = ResponsesSseParser::default();
        let inline = p3.parse(&json!({
            "type": "response.output_item.added",
            "item": {
                "type": "function_call",
                "id": "fc_inline",
                "call_id": "call_inline",
                "name": "fs.read",
                "arguments": "{\"path\":\"README.md\"}"
            }
        }));
        assert!(matches!(
            inline.as_slice(),
            [Delta::ToolCall(tc)] if tc.args_chunk.as_deref() == Some("{\"path\":\"README.md\"}")
        ));

        assert!(matches!(
            map_status_error(400, "Prompt is too long for model".to_string(), None),
            LlmError::ContextLength(_)
        ));

        // Gateways that omit arguments.delta and only send function_call_arguments.done must still work
        let mut p4 = ResponsesSseParser::default();
        let _ = p4.parse(&json!({
            "type": "response.output_item.added",
            "item": { "type": "function_call", "id": "fc_done", "call_id": "call_done", "name": "fs.list", "arguments": "" }
        }));
        let from_done = p4.parse(&json!({
            "type": "response.function_call_arguments.done",
            "item_id": "fc_done",
            "arguments": "{\"path\":\".\"}"
        }));
        assert!(matches!(
            from_done.as_slice(),
            [Delta::ToolCall(tc)] if tc.args_chunk.as_deref() == Some("{\"path\":\".\"}")
        ));
        // Subsequent output_item.done must NOT duplicate already-emitted arguments
        let dup = p4.parse(&json!({
            "type": "response.output_item.done",
            "item": { "type": "function_call", "id": "fc_done", "arguments": "{\"path\":\".\"}" }
        }));
        assert!(dup.is_empty(), "must not duplicate arguments on item.done");
    }
}
