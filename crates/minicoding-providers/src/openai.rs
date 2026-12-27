//! `OpenAI` 兼容 provider（支持 `OpenAI` / Azure `OpenAI` / Ollama 等 `OpenAI` 风格 API）。
//!
//! 通过 `reqwest` 发起 POST `{api_base}/chat/completions`，`stream: true`，按 SSE
//! 协议解析响应，转换为 [`Delta`]。HTTP 状态码映射到 [`LlmError`]：
//! 429 → `RateLimited`（携带 `Retry-After`），5xx → `Server`，其它 4xx → `Client`。

use futures::StreamExt;
use minicoding_core::model::{ContentBlock, LlmError, Message, Role, StopReason, ToolContent};
use minicoding_core::provider::{
    BoxFuture, BoxStream, Capabilities, ChatRequest, Delta, LlmProvider, Tokenizer, ToolCallDelta,
    Usage,
};
#[cfg(test)]
use reqwest::header::RETRY_AFTER;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use serde_json::{Value, json};
use std::sync::Arc;
use tracing::debug;

use crate::tokenizer::TiktokenTokenizer;

/// Provider 标识。
pub const PROVIDER_ID: &str = "openai";

/// `OpenAI` 兼容 LLM provider。
///
/// 构造后通过 `Arc<dyn LlmProvider>` 注入 Runtime。所有方法返回 `BoxFuture` /
/// `BoxStream`，保证 `dyn` 兼容（见 `core::provider::trait`）。
pub struct OpenAiProvider {
    /// 自定义显示名（`None` 时回退到 `PROVIDER_ID`）。
    display_name: Option<String>,
    api_base: String,
    /// 凭证重解析器（每次请求 resolve，缓存 ≤TTL；不再持有构造期一次性快照）。
    resolver: Arc<crate::common::CredentialResolver>,
    model: String,
    client: reqwest::Client,
    tokenizer: Arc<TiktokenTokenizer>,
    /// 显式视觉能力覆盖（`None` = 查内置模型目录，`Some(v)` = 强制覆盖，供自定义网关模型使用）。
    supports_vision_override: Option<bool>,
}

impl std::fmt::Debug for OpenAiProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenAiProvider")
            .field("display_name", &self.display_name)
            .field("api_base", &self.api_base)
            .field("model", &self.model)
            .field("tokenizer", &self.tokenizer.kind())
            // 不输出凭证内容（C-04：日志脱敏）
            .field("api_key", &"<resolver>")
            .finish_non_exhaustive()
    }
}

impl OpenAiProvider {
    /// 构造 provider。
    ///
    /// `api_base` 形如 `https://api.openai.com/v1`，无需尾部 `/`；`model` 决定分词器与
    /// 请求中的 `model` 字段。`display_name` 为自定义显示名（`None` 时回退到 `"openai"`）。
    ///
    /// # Errors
    /// - `reqwest::Client` 初始化失败 → [`LlmError::Network`]
    /// - 分词器加载失败 → [`LlmError::Parse`]
    pub fn new(
        api_base: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Result<Self, LlmError> {
        Self::with_name(None, api_base, api_key, model)
    }

    /// 构造 provider 并指定自定义显示名。
    ///
    /// `display_name` 为 `None` 时 `id()` 回退到 `PROVIDER_ID`（`"openai"`）；
    /// 为 `Some("deepseek")` 时 `id()` 返回 `"deepseek"`，用于日志/metrics 维度区分。
    ///
    /// # Errors
    /// - `reqwest::Client` 初始化失败 → [`LlmError::Network`]
    /// - 分词器加载失败 → [`LlmError::Parse`]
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
                // 本机环回 OpenAI 兼容服务（Ollama / vLLM / LM Studio）免鉴权，绝不泄漏宿主 OPENAI_API_KEY（C-04）。
                crate::common::CredentialResolver::new(
                    crate::common::credential::DEFAULT_TTL,
                    Arc::new(|_| Ok(None)),
                )
            } else {
                crate::common::CredentialResolver::from_env()
            }
        } else {
            crate::common::CredentialResolver::static_key(PROVIDER_ID, key)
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

    /// 显式覆盖多模态视觉能力（用于未知自定义 `OpenAI` 兼容网关模型，如 `agnes-3.0-flash`）。
    #[must_use]
    pub const fn with_supports_vision(mut self, supports_vision: Option<bool>) -> Self {
        self.supports_vision_override = supports_vision;
        self
    }

    /// 构造 POST 请求体（OpenAI chat completions 格式，`stream: true`）。
    // 保留 `&self` 接收者（`unused_self`）： 起 model 取自 `req.params.model`
    // （turn 边界热换 model），改为关联函数会波及多处测试调用点；`&self` 风格与
    // `message_to_openai` 等辅助保持一致。
    #[allow(clippy::unused_self)]
    fn build_request_body(&self, req: &ChatRequest) -> Value {
        // Fall back to provider default model when request model is empty (e.g., L2 summary / failover).
        let model = if req.params.model.is_empty() {
            &self.model
        } else {
            &req.params.model
        };
        let supports_vision = self.supports_vision_override.unwrap_or_else(|| {
            minicoding_core::provider::lookup_model(model).is_some_and(|spec| spec.supports_vision)
        });

        let mut messages = Vec::with_capacity(req.messages.len() + 1);
        if !req.system.is_empty() {
            let clean_sys = req
                .system
                .replace(minicoding_core::prompt::EPHEMERAL_SYSTEM_DELIMITER, "\n\n");
            messages.push(json!({"role": "system", "content": clean_sys}));
        }
        for m in &req.messages {
            messages.push(message_to_openai_with_vision(m, supports_vision));
        }

        let mut body = json!({
            "model": model,
            "messages": messages,
            "stream": true,
            "stream_options": {"include_usage": true},
        });
        // 会话级稳定缓存路由键——提升长会话
        // prompt cache 命中率（OpenAI 自动缓存对 >1024 token 前缀生效，
        // cache_key 改善多请求间的缓存亲和性）。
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
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.input_schema,
                        }
                    })
                })
                .collect();
            body["tools"] = Value::Array(tools);
        }

        // Reasoning models (o1/o3/o4/gpt-5) reject custom sampling/stop/seed parameters.
        let reasoning_model = uses_max_completion_tokens(model);
        if !reasoning_model && let Some(t) = req.params.temperature {
            body["temperature"] = json!(t);
        }
        if !reasoning_model && let Some(t) = req.params.top_p {
            body["top_p"] = json!(t);
        }
        if !reasoning_model && !req.params.stop.is_empty() {
            body["stop"] = json!(req.params.stop);
        } else if reasoning_model && !req.params.stop.is_empty() {
            tracing::warn!(
                model,
                "OpenAI 推理模型不支持 `stop` 参数，已忽略（避免 400）"
            );
        }
        if !reasoning_model && let Some(seed) = req.params.seed {
            body["seed"] = json!(seed);
        } else if reasoning_model && req.params.seed.is_some() {
            tracing::warn!(
                model,
                "OpenAI 推理模型不支持 `seed` 参数，已忽略（避免 400）"
            );
        }
        if let Some(m) = req.params.max_output_tokens {
            if uses_max_completion_tokens(model) {
                body["max_completion_tokens"] = json!(m);
            } else {
                body["max_tokens"] = json!(m);
            }
        }
        if req.params.thinking_budget_tokens.is_some() {
            tracing::warn!(
                model,
                "OpenAI 兼容 API 不支持 `thinking_budget_tokens`（Anthropic 概念），已忽略"
            );
        }
        body
    }

    /// 构造鉴权 headers（每次请求经 resolver 重解析凭证，换 key 零重启；本机环回端点允许无密钥访问）。
    fn auth_headers(&self) -> Result<HeaderMap, LlmError> {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        match self.resolver.resolve(PROVIDER_ID)? {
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

impl LlmProvider for OpenAiProvider {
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
            // 优先 MINICODING_CONTEXT_WINDOW → 动态模型目录（含本地 models.json 覆盖）→ 128K 保守默认
            context_window: model_context_window(&self.model),
            max_output: catalog.map_or(4_096, |m| m.max_output),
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
            // 统一请求规整：清洗超长/非法 tool_call_id、剥离 Anthropic thinking 块并为推理模型剥离不支持的采样参数。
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
            //  api_base 为空时 URL 变成 `/chat/completions`（reqwest 相对路径
            // 断裂）。兜底默认值（`https://api.openai.com/v1`）仅用于日志整洁，实际
            // 请求会因凭证缺失失败。
            let url = if base.is_empty() {
                "https://api.openai.com/v1/chat/completions".to_string()
            } else {
                format!("{base}/chat/completions")
            };

            debug!(target: "minicoding::provider::openai", model = %self.model, url = %url, "POST chat/completions stream");

            // 发送/状态检查/行解码统一走 common::stream_runner；
            // `[DONE]` 哨兵是 OpenAI 特有语义，保留在 provider 侧过滤。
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

            // SSE data payload：先滤 `[DONE]` 哨兵（OpenAI 特有），流内 `{"error": ...}` 映射为结构化 `LlmError`
            let sse = crate::common::sse::from_response(resp);
            let filtered = sse.filter(|ev| {
                let keep = !matches!(ev, Ok(data) if data == "[DONE]");
                std::future::ready(keep)
            });
            let delta_stream = crate::common::stream_runner::lines_to_deltas_fallible(
                Box::pin(filtered),
                parse_chunk_fallible,
            );

            Ok(Box::pin(delta_stream) as BoxStream<'static, _>)
        })
    }

    fn count_tokens(&self, messages: &[Message]) -> BoxFuture<'_, usize> {
        let n = self.tokenizer.count_messages(messages);
        Box::pin(async move { n })
    }
}

/// 将 [`Message`] 映射到 `OpenAI` chat completions wire format（默认非视觉降级兼容入口）。
#[cfg(test)]
fn message_to_openai(m: &Message) -> Value {
    message_to_openai_with_vision(m, false)
}

/// 将 [`Message`] 映射到 `OpenAI` chat completions wire format；
/// 当 `supports_vision == true` 且 `Role::User` 含图片块时输出标准 `image_url` 多模态内容数组。
fn message_to_openai_with_vision(m: &Message, supports_vision: bool) -> Value {
    let role = role_str(&m.role);

    if supports_vision
        && m.role == Role::User
        && m.content
            .iter()
            .any(|b| matches!(b, ContentBlock::Image { .. }))
    {
        let mut parts: Vec<Value> = Vec::with_capacity(m.content.len());
        for block in &m.content {
            match block {
                ContentBlock::Text { text } => {
                    if !text.is_empty() {
                        parts.push(json!({ "type": "text", "text": text }));
                    }
                }
                ContentBlock::Image { mime, data } => {
                    parts.push(json!({
                        "type": "image_url",
                        "image_url": {
                            "url": format!("data:{mime};base64,{data}")
                        }
                    }));
                }
                ContentBlock::ToolResult { content, .. } => {
                    parts.push(json!({ "type": "text", "text": tool_content_to_string(content) }));
                }
                ContentBlock::ToolUse(_) | ContentBlock::Thinking { .. } => {}
            }
        }
        return json!({ "role": role, "content": parts });
    }

    let text = extract_text(&m.content);

    // tool 响应消息：role=tool + tool_call_id + content
    // C-05：工具结果回灌 LLM 时包裹 `<tool_output>` 边界，防 LLM 把输出当指令执行。
    if m.role == Role::Tool {
        let mut obj = serde_json::Map::new();
        obj.insert("role".to_string(), Value::String(role.to_string()));
        // tool_call_id 优先取消息字段；运行时构造的 tool 消息只填在
        // `ContentBlock::ToolResult.call_id`（见 rt.rs tool_result_message），缺失时回退。
        let call_id = crate::common::tool_call_id_of(m);
        if let Some(call_id) = call_id {
            obj.insert("tool_call_id".to_string(), Value::String(call_id));
        }
        obj.insert(
            "content".to_string(),
            Value::String(crate::common::wrap_tool_output(&text)),
        );
        return Value::Object(obj);
    }

    // assistant + tool_calls
    if m.role == Role::Assistant && !m.tool_calls.is_empty() {
        let tool_calls: Vec<Value> = m
            .tool_calls
            .iter()
            .map(|tc| {
                json!({
                    "id": tc.id,
                    "type": "function",
                    "function": {
                        "name": tc.name,
                        "arguments": tc.input.to_string(),
                    }
                })
            })
            .collect();
        let mut obj = serde_json::Map::new();
        obj.insert("role".to_string(), Value::String(role.to_string()));
        obj.insert("tool_calls".to_string(), Value::Array(tool_calls));
        if text.is_empty() {
            obj.insert("content".to_string(), Value::Null);
        } else {
            obj.insert("content".to_string(), Value::String(text));
        }
        return Value::Object(obj);
    }

    // 默认 system / user / assistant 纯文本
    json!({"role": role, "content": text})
}

/// 不支持视觉的 provider 收到图片块时的占位文本（C-05：显式告知而非静默丢弃）。
const IMAGE_OMITTED_PLACEHOLDER: &str = "[image omitted: 当前模型通道不支持图片输入]";

/// 从 `ContentBlock` 列表提取文本（含 `ToolResult` 内容；忽略冗余 `ToolUse`）。
///
/// `Image` 块替换为占位文本而非静默丢弃：静默丢弃
/// 会让 LLM 看到的对话凭空少一块内容且无任何提示，模型可能对"未提供的图"
/// 产生幻觉应答。
fn extract_text(blocks: &[ContentBlock]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text: t } => parts.push(t.clone()),
            ContentBlock::ToolResult { content, .. } => {
                parts.push(tool_content_to_string(content));
            }
            ContentBlock::Image { .. } => {
                parts.push(IMAGE_OMITTED_PLACEHOLDER.to_string());
            }
            ContentBlock::ToolUse(_) | ContentBlock::Thinking { .. } => {}
        }
    }
    parts.join("\n")
}

/// 将 [`ToolContent`] 序列化为字符串（OpenAI tool 响应只接受 string content）。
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

/// 返回 role 的小写字符串表示。
fn role_str(role: &Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

/// HTTP 状态码 → [`LlmError`]。
fn map_status_error(status: u16, body: String, retry_after_ms: Option<u64>) -> LlmError {
    match status {
        429 => LlmError::RateLimited { retry_after_ms },
        // 结构化分类——401/403 换 key 可恢复；
        // 超长错误（`context_length_exceeded`/`maximum context length`）供
        // Runtime 结构化识别"该压缩了"。
        401 | 403 => LlmError::AuthInvalid(body),
        s if (500..600).contains(&s) => LlmError::Server { status: s, body },
        s if s == 400 && is_context_length_body(&body) => LlmError::ContextLength(body),
        s => LlmError::Client { status: s, body },
    }
}

/// 响应体是否为上下文超长错误（OpenAI `context_length_exceeded`
/// 错误码 / 兼容网关的 `maximum context length` 文案）。
fn is_context_length_body(body: &str) -> bool {
    body.contains("context_length_exceeded") || body.contains("maximum context length")
}

/// 从限流响应头解析重试毫秒数（支持 `retry-after-ms`、`Retry-After` 秒/浮点/HTTP-Date 与 `x-ratelimit-reset-*`）。
fn retry_after_ms(headers: &HeaderMap) -> Option<u64> {
    crate::common::parse_retry_after_ms(headers)
}

/// 可报错分块解析器：兼容 `OpenRouter` / Azure / `DeepSeek` / vLLM 等兼容网关在 HTTP 200 SSE 流内
/// 返回 `{"error": {"message": "...", "code": "..."}}`，防止错误被静默吞掉导致空成功回复。
fn parse_chunk_fallible(chunk: &Value) -> Vec<Result<Delta, LlmError>> {
    if let Some(err_val) = chunk.get("error")
        && !err_val.is_null()
    {
        let code = err_val
            .get("code")
            .or_else(|| err_val.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let msg = err_val
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| err_val.as_str())
            .unwrap_or("upstream stream error")
            .to_string();
        let lower_code = code.to_ascii_lowercase();
        let lower_msg = msg.to_ascii_lowercase();
        let mapped = if lower_code.contains("context_length")
            || lower_msg.contains("context_length")
            || lower_msg.contains("maximum context length")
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
    parse_chunk(chunk).into_iter().map(Ok).collect()
}

/// 解析 `OpenAI` chunk JSON，转换为零到多个 [`Delta`]。
///
/// 单个 chunk 可能同时包含 `delta.content` 与 `delta.tool_calls`（多个分片），统一展开为
/// 顺序 `Delta`。`finish_reason` 出现时附 `Delta::Stop`；`usage` 出现时附 `Delta::Usage`。
fn parse_chunk(chunk: &Value) -> Vec<Delta> {
    let mut deltas = Vec::new();

    if let Some(choices) = chunk.get("choices").and_then(Value::as_array)
        && let Some(choice) = choices.first()
    {
        if let Some(delta) = choice.get("delta") {
            // Non-empty `delta.refusal` maps to `StopReason::Filtered`; prefer it over finish_reason.
            if let Some(refusal) = delta.get("refusal").and_then(Value::as_str)
                && !refusal.is_empty()
            {
                deltas.push(Delta::Stop(StopReason::Filtered {
                    reason: refusal.to_string(),
                }));
            }
            // 思考过程：DeepSeek 用 `reasoning_content`，OpenAI o 系列用 `reasoning`
            if let Some(reasoning) = delta
                .get("reasoning_content")
                .or_else(|| delta.get("reasoning"))
                .and_then(Value::as_str)
                && !reasoning.is_empty()
            {
                deltas.push(Delta::Reasoning(reasoning.to_string()));
            }
            if let Some(content) = delta.get("content").and_then(Value::as_str)
                && !content.is_empty()
            {
                deltas.push(Delta::Text(content.to_string()));
            }
            if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
                for tc in tool_calls {
                    let index = u32_from_json(tc.get("index"));
                    let id = tc.get("id").and_then(Value::as_str).map(String::from);
                    let function = tc.get("function");
                    let name = function
                        .and_then(|f| f.get("name"))
                        .and_then(Value::as_str)
                        .map(String::from);
                    let args_chunk = function
                        .and_then(|f| f.get("arguments"))
                        .and_then(Value::as_str)
                        .map(String::from);
                    deltas.push(Delta::ToolCall(ToolCallDelta {
                        index,
                        id,
                        name,
                        args_chunk,
                    }));
                }
            }
        }
        // refusal 已推 Filtered 的 chunk，其 `finish_reason` 若为
        // `content_filter` 不再重复推 Stop（双 Stop 修复）。
        //   refusal 存在时无论 finish_reason 为何（含 "stop"）
        // 都跳过——否则推 Filtered + EndTurn 双重 Stop，消费端首个 Stop 即停
        // 会错过后续 Usage delta。
        let refusal_pushed = choice
            .get("delta")
            .and_then(|d| d.get("refusal"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str)
            && !reason.is_empty()
            && !refusal_pushed
        {
            deltas.push(Delta::Stop(map_stop_reason(reason)));
        }
    }

    if let Some(usage) = chunk.get("usage")
        && !usage.is_null()
    {
        deltas.push(Delta::Usage(parse_usage(usage)));
    }

    deltas
}

/// 判断模型是否为 `OpenAI` 推理系（`o1`/`o3`/`o4`/`gpt-5` 前缀，大小写不敏感）。
///
/// 推理系模型已废弃 `max_tokens` 参数（改用 `max_completion_tokens`），且拒绝
/// 自定义 `temperature`（发送即 400）。DeepSeek 等兼容网关仍只认旧参数，故按
/// 模型前缀区分。注意与 `tokenizer::uses_o200k_vocab` 的差异：`gpt-4o` 用
/// `o200k` 词表但**不是**推理系（接受 `max_tokens` 与 `temperature`）——两者
/// 语义不同，不可合并为单一判定（曾尝试合并，回归测试拦截）。
fn uses_max_completion_tokens(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    // 剥离兼容网关命名空间前缀（如 `openai/o3-mini`、`deepseek/deepseek-r1`），与 transform.rs 口径一致。
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    ["o1", "o3", "o4", "o5", "gpt-5", "deepseek-r"]
        .iter()
        .any(|prefix| base.starts_with(prefix))
}

/// 按模型前缀估算上下文窗口。
///
/// 目的：避免**高估**小窗口模型的 `context_window`——高估使压缩触发过晚，真实
/// 请求 400 超窗（`LlmError::ContextLength` 紧急压缩兜底，rt.rs ）。
/// 已知小窗口模型收敛；其余保持 128K 保守默认（低估方向安全：压缩提前不越界）。
///
///   `MINICODING_CONTEXT_WINDOW` 环境变量可覆盖估算值（整数，
/// 如 `32768`），用于新模型/自定义部署等前缀表未覆盖的场景。未设置时走
/// 前缀启发式并打 warn（默认值 128K 计入——若模型实际窗口更小，须用户配
/// 置覆盖以防压缩触发过晚致真实 400）。
fn model_context_window(model: &str) -> usize {
    minicoding_core::provider::resolve_context_window(model, 128_000)
}

/// 解析 `OpenAI` `usage` 对象为 [`Usage`]。
///
/// 推理模型（o1/o3/o4/gpt-5）的
/// `completion_tokens_details.reasoning_tokens` 计入计费 output——此前只读
/// `completion_tokens`，推理模型输出 token 系统性低估 30-80%，压缩触发时机
/// 与预算判定错误。折叠进 `output_tokens`（保持 `Usage` API 不变）：
/// 计费口径 = 正文 + 推理 token。
fn parse_usage(usage: &Value) -> Usage {
    let completion = usize_from_json(usage.get("completion_tokens"));
    let reasoning = usage
        .get("completion_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(usize_from_option)
        .unwrap_or(0);
    Usage {
        input_tokens: usize_from_json(usage.get("prompt_tokens")),
        output_tokens: completion.saturating_add(reasoning),
        cache_read: usage
            .get("prompt_tokens_details")
            .and_then(|d| d.get("cached_tokens"))
            .and_then(usize_from_option),
        cache_write: None,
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

/// 从 `&Value` 取 `usize`，超界返回 `None`（用于 `.and_then` 链）。
fn usize_from_option(v: &Value) -> Option<usize> {
    v.as_u64().and_then(|n| usize::try_from(n).ok())
}

/// `OpenAI` `finish_reason` → [`StopReason`]。
fn map_stop_reason(reason: &str) -> StopReason {
    match reason {
        "stop" => StopReason::EndTurn,
        "length" => StopReason::MaxTokens,
        "tool_calls" | "function_call" => StopReason::ToolUse,
        "content_filter" => StopReason::Filtered {
            reason: "content_filter".to_string(),
        },
        _ => StopReason::Stopped,
    }
}

#[cfg(test)]
#[path = "openai_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "openai_stream_tests.rs"]
mod stream_tests;
