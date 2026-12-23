//! Ollama provider（`/api/chat` NDJSON 流，`features.md` ）。
//!
//! 通过 `reqwest` 发起 POST `{api_base}/api/chat`，`stream: true`，按 NDJSON 协议解析
//! 响应（每行一个 JSON 对象，以 `\n` 分隔）。与 `OpenAI`/`Anthropic` 的关键差异：
//!
//! - **无鉴权**：本地服务，默认 `http://localhost:11434`，无 `Authorization` 头；
//! - **NDJSON 流**：每行一个 JSON 对象（非 SSE 事件），字段 `message.content` 为文本增量，
//!   `message.tool_calls` 为工具调用（一次性，非分片），`done: true` 标记结束；
//! - **system 角色**：Ollama 接受 `messages` 中的 `system` role（不分离）；
//! - **工具调用**：`tool_calls[].function.{name,arguments}`，`arguments` 为 JSON 对象
//!   （非字符串，与 `OpenAI` 不同），转换时需序列化为字符串以适配 `ToolCall::input`；
//! - **token 统计**：`done: true` 行携带 `prompt_eval_count`/`eval_count`（非流式 usage）。
//!
//! HTTP 状态码映射同 `OpenAI`：429 → `RateLimited`，5xx → `Server`，其它 4xx → `Client`。
//! 重试由 `RetryProvider` 装饰。

use minicoding_core::model::{ContentBlock, LlmError, Message, Role, StopReason, ToolContent};
use minicoding_core::provider::{
    BoxFuture, BoxStream, Capabilities, ChatRequest, Delta, LlmProvider, Tokenizer, ToolCallDelta,
    Usage,
};
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderValue};
use serde_json::{Value, json};
use std::sync::Arc;
use tracing::debug;

use crate::tokenizer::TiktokenTokenizer;

/// Provider 标识。
pub const PROVIDER_ID: &str = "ollama";

/// 默认 API base（本地 Ollama 服务）。
pub const DEFAULT_API_BASE: &str = "http://localhost:11434";

/// Ollama LLM provider。
///
/// 构造后通过 `Arc<dyn LlmProvider>` 注入 Runtime。token 计数复用 `TiktokenTokenizer`
/// （Ollama 未提供分词器，本地模型多为 Llama 系列，`cl100k_base` 为合理近似）。
pub struct OllamaProvider {
    /// 自定义显示名（`None` 时回退到 `PROVIDER_ID`）。
    display_name: Option<String>,
    api_base: String,
    model: String,
    client: reqwest::Client,
    tokenizer: Arc<TiktokenTokenizer>,
    /// 构造时快照的 `OLLAMA_KEEP_ALIVE`（模型驻留时间）。
    keep_alive: Option<String>,
    /// 构造时读取的 `OLLAMA_NUM_CTX`（显式上下文）。
    num_ctx: Option<usize>,
    /// 显式多模态覆盖（来自 `[provider] supports_vision = true|false`，支持本地视觉模型如 `qwen2.5vl` / `llava`）。
    supports_vision_override: Option<bool>,
}

impl std::fmt::Debug for OllamaProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OllamaProvider")
            .field("display_name", &self.display_name)
            .field("api_base", &self.api_base)
            .field("model", &self.model)
            .field("tokenizer", &self.tokenizer.kind())
            .finish_non_exhaustive()
    }
}

impl OllamaProvider {
    /// 构造 provider。
    ///
    /// `api_base` 形如 `http://localhost:11434`（无需尾部 `/`）；`model` 决定请求中的
    /// `model` 字段与分词器选择。
    ///
    /// # Errors
    /// - `reqwest::Client` 初始化失败 → [`LlmError::Network`]
    /// - 分词器加载失败 → [`LlmError::Parse`]
    pub fn new(api_base: impl Into<String>, model: impl Into<String>) -> Result<Self, LlmError> {
        Self::with_name(None, api_base, model)
    }

    /// 构造 provider 并指定自定义显示名。
    ///
    /// `display_name` 为 `None` 时 `id()` 回退到 `PROVIDER_ID`（`"ollama"`）。
    ///
    /// # Errors
    /// - `reqwest::Client` 初始化失败 → [`LlmError::Network`]
    /// - 分词器加载失败 → [`LlmError::Parse`]
    pub fn with_name(
        display_name: Option<String>,
        api_base: impl Into<String>,
        model: impl Into<String>,
    ) -> Result<Self, LlmError> {
        let model_str = model.into();
        let tokenizer = TiktokenTokenizer::new_for_model(&model_str).map_err(LlmError::Parse)?;
        let client = crate::common::shared_http_client()?;
        // Snapshot Ollama environment options at construction time for deterministic behavior.
        let keep_alive = std::env::var("OLLAMA_KEEP_ALIVE")
            .ok()
            .filter(|v| !v.trim().is_empty());
        let num_ctx = std::env::var("OLLAMA_NUM_CTX")
            .ok()
            .and_then(|raw| raw.parse::<usize>().ok())
            .filter(|n| *n > 0);
        Ok(Self {
            display_name,
            api_base: api_base.into(),
            model: model_str,
            client,
            tokenizer: Arc::new(tokenizer),
            keep_alive,
            num_ctx,
            supports_vision_override: None,
        })
    }

    /// 显式覆盖多模态图片输入支持声明（`Some(true)` 时通过 Ollama `images` 字段透传 base64 图片）。
    #[must_use]
    pub const fn with_supports_vision(mut self, supports_vision: Option<bool>) -> Self {
        self.supports_vision_override = supports_vision;
        self
    }

    /// 构造 POST 请求体（Ollama chat 格式，`stream: true`）。
    // 保留 `&self` 接收者（`unused_self`）： 起 model 取自 `req.params.model`，
    // 改为关联函数会波及多处测试调用点。
    #[allow(clippy::unused_self)]
    fn build_request_body(&self, req: &ChatRequest) -> Value {
        let mut messages: Vec<Value> = Vec::with_capacity(req.messages.len() + 1);
        if !req.system.is_empty() {
            let clean_sys = req
                .system
                .replace(minicoding_core::prompt::EPHEMERAL_SYSTEM_DELIMITER, "\n\n");
            messages.push(json!({"role": "system", "content": clean_sys}));
        }
        let supports_vision = self.capabilities().supports_vision;
        for m in &req.messages {
            messages.push(message_to_ollama(m, supports_vision));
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
        });
        // 模型驻留时间（Go duration 语法，由构造时快照自 OLLAMA_KEEP_ALIVE）。
        if let Some(ka) = &self.keep_alive {
            body["keep_alive"] = json!(ka);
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

        // Ollama 选项参数（temperature/top_p 等放 `options` 对象）
        let mut options = serde_json::Map::new();
        if let Some(t) = req.params.temperature {
            options.insert("temperature".to_string(), json!(t));
        }
        if let Some(t) = req.params.top_p {
            options.insert("top_p".to_string(), json!(t));
        }
        if let Some(m) = req.params.max_output_tokens {
            options.insert("num_predict".to_string(), json!(m));
        }
        if !req.params.stop.is_empty() {
            options.insert("stop".to_string(), json!(req.params.stop));
        }
        if let Some(seed) = req.params.seed {
            options.insert("seed".to_string(), json!(seed));
        }
        // Forward `num_ctx` only when explicitly configured via `OLLAMA_NUM_CTX` so Modelfile defaults remain intact.
        if let Some(num_ctx) = self.num_ctx {
            options.insert("num_ctx".to_string(), json!(num_ctx));
        }
        if !options.is_empty() {
            body["options"] = Value::Object(options);
        }
        body
    }

    /// 构造请求 headers（仅 `Content-Type`，Ollama 无鉴权）。
    fn headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers
    }
}

impl LlmProvider for OllamaProvider {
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
            //   本地模型上下文窗口取决于模型/Modelfile 配置——
            // 若显式设置 `OLLAMA_NUM_CTX`（构造时快照），直接采用该值
            // （防"capability 声明 8192 而实际 32K/2K 导致过早/过晚压缩"；且请求
            // options 已随 num_ctx 下发，capabilities 与请求行为一致）。未设置时
            // 保守 8K（可通过 Modelfile 调整，低估方向安全）。
            // 经 `effective_context_window` 支持 `MINICODING_CONTEXT_WINDOW`
            // env 覆盖（与 OpenAI/Anthropic 单一事实来源）。
            context_window: if let Some(ctx) = self.num_ctx {
                crate::common::effective_context_window(ctx)
            } else {
                minicoding_core::provider::resolve_context_window(&self.model, 8_192)
            },
            max_output: 4_096,
        }
    }

    fn tokenizer(&self) -> Arc<dyn Tokenizer> {
        self.tokenizer.clone()
    }

    fn chat_stream(
        &self,
        req: ChatRequest,
    ) -> BoxFuture<'_, Result<BoxStream<'static, Result<Delta, LlmError>>, LlmError>> {
        Box::pin(async move {
            let body = self.build_request_body(&req);
            let url = format!("{}/api/chat", self.api_base.trim_end_matches('/'));

            debug!(
                target: "minicoding::provider::ollama",
                model = %self.model, url = %url, "POST api/chat stream"
            );

            // 统一管道；Ollama 不解析 Retry-After（恒 None）
            let request = self.client.post(&url).headers(Self::headers()).json(&body);
            let resp = crate::common::stream_runner::send_and_check(request, |status, body, _| {
                map_status_error(status, body)
            })
            .await?;

            // NDJSON 解析：每行一个 JSON 对象，`done` 字段判断结束
            let ndjson = crate::common::ndjson::from_response(resp);
            //  index 跨行累计（闭包捕获计数器），防撞 index=0
            let mut next_index = 0u32;
            let delta_stream =
                crate::common::stream_runner::lines_to_deltas(Box::pin(ndjson), move |v| {
                    parse_chunk(v, &mut next_index)
                });

            Ok(Box::pin(delta_stream) as BoxStream<'static, _>)
        })
    }

    fn count_tokens(&self, messages: &[Message]) -> BoxFuture<'_, usize> {
        let n = self.tokenizer.count_messages(messages);
        Box::pin(async move { n })
    }
}

/// 将 [`Message`] 映射到 Ollama chat wire format（与 `OpenAI` 类似，但 `arguments` 为对象；视觉开启时携带 `images`）。
fn message_to_ollama(m: &Message, supports_vision: bool) -> Value {
    let role = role_str(&m.role);
    let (text, images) = extract_text_and_images(&m.content, supports_vision);

    // tool 响应消息：role=tool + tool_call_id + content
    // C-05：工具结果回灌 LLM 时包裹 `<tool_output>` 边界，防 LLM 把输出当指令执行。
    if m.role == Role::Tool {
        let mut obj = serde_json::Map::new();
        obj.insert("role".to_string(), Value::String(role.to_string()));
        // tool_call_id 优先取消息字段；运行时构造的 tool 消息只填在
        // `ContentBlock::ToolResult.call_id`（见 rt.rs tool_result_message），缺失时回退。
        if let Some(call_id) = crate::common::tool_call_id_of(m) {
            obj.insert("tool_call_id".to_string(), Value::String(call_id));
        }
        obj.insert(
            "content".to_string(),
            Value::String(crate::common::wrap_tool_output(&text)),
        );
        return Value::Object(obj);
    }

    // assistant + tool_calls：Ollama 的 arguments 是 JSON 对象（非字符串）
    if m.role == Role::Assistant && !m.tool_calls.is_empty() {
        let tool_calls: Vec<Value> = m
            .tool_calls
            .iter()
            .map(|tc| {
                json!({
                    "function": {
                        "name": tc.name,
                        "arguments": tc.input,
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

    // 默认 system / user / assistant 纯文本（视觉开启且含图片时附带 Ollama `images` 字段）
    if images.is_empty() {
        json!({"role": role, "content": text})
    } else {
        json!({"role": role, "content": text, "images": images})
    }
}

/// 不支持视觉的 provider 收到图片块时的占位文本（C-05：显式告知而非静默丢弃）。
const IMAGE_OMITTED_PLACEHOLDER: &str = "[image omitted: 当前模型通道不支持图片输入]";

/// 从 `ContentBlock` 列表提取文本与可选 base64 图片列表（不支持视觉时用占位文本提示）。
fn extract_text_and_images(
    blocks: &[ContentBlock],
    supports_vision: bool,
) -> (String, Vec<String>) {
    let mut parts: Vec<String> = Vec::new();
    let mut images: Vec<String> = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text { text: t } => parts.push(t.clone()),
            ContentBlock::ToolResult { content, .. } => {
                parts.push(tool_content_to_string(content));
            }
            ContentBlock::Image { data, .. } => {
                if supports_vision {
                    images.push(data.clone());
                } else {
                    parts.push(IMAGE_OMITTED_PLACEHOLDER.to_string());
                }
            }
            ContentBlock::ToolUse(_) | ContentBlock::Thinking { .. } => {}
        }
    }
    (parts.join("\n"), images)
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

/// 返回 role 的小写字符串表示。
fn role_str(role: &Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

/// HTTP 状态码 → [`LlmError`]（Ollama 不返回 `Retry-After`，429 仍映射为 `RateLimited`）。
fn map_status_error(status: u16, body: String) -> LlmError {
    match status {
        429 => LlmError::RateLimited {
            retry_after_ms: None,
        },
        s if (500..600).contains(&s) => LlmError::Server { status: s, body },
        s => LlmError::Client { status: s, body },
    }
}

/// 解析 Ollama NDJSON 行，转换为零到多个 [`Delta`]。
///
/// 每行结构：
/// - 流中：`{"message": {"role": "assistant", "content": "...", "tool_calls": [...]}, "done": false}`
/// - 结束：`{"done": true, "prompt_eval_count": N, "eval_count": M, ...}`
///
/// 工具调用一次性出现（非分片），统一映射为 `Delta::ToolCall`（`args_chunk` 为完整 JSON）。
/// `next_index` 为跨行累计的 `tool_call` 序号（此前每行 `enumerate` 从 0 起，
/// 跨 NDJSON 行的两个单元素 `tool_calls` 会撞 `index=0`，accumulator 按 index 合并
/// 会把第二个调用的字段并入第一个）。
fn parse_chunk(chunk: &Value, next_index: &mut u32) -> Vec<Delta> {
    let mut deltas = Vec::new();

    // 文本增量
    if let Some(message) = chunk.get("message") {
        // 思考过程（deepseek-r1 等带 reasoning 的模型；部分接口用 reasoning_content）
        if let Some(reasoning) = message
            .get("reasoning")
            .or_else(|| message.get("reasoning_content"))
            .and_then(Value::as_str)
            && !reasoning.is_empty()
        {
            deltas.push(Delta::Reasoning(reasoning.to_string()));
        }
        if let Some(content) = message.get("content").and_then(Value::as_str)
            && !content.is_empty()
        {
            deltas.push(Delta::Text(content.to_string()));
        }

        // 工具调用（一次性，非分片）
        if let Some(tool_calls) = message.get("tool_calls").and_then(Value::as_array) {
            for tc in tool_calls {
                let function = tc.get("function");
                let name = function
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                    .map(String::from);
                // Ollama 的 arguments 是 JSON 对象，序列化为字符串以适配 ToolCallDelta
                let args_chunk = function
                    .and_then(|f| f.get("arguments"))
                    .map(ToString::to_string);
                // Ollama `/api/chat` 不返回
                // tool_calls[].id——此前兜底为空串，并行工具调用全部 id=""
                // 相互碰撞，回灌消息换 provider 重放必 400。合成稳定占位 id。
                let id: Option<String> = function
                    .and_then(|f| f.get("id"))
                    .and_then(Value::as_str)
                    .map(String::from)
                    .or_else(|| Some(format!("ollama-call-{}-{}", *next_index, ulid::Ulid::new())));
                let index = *next_index;
                *next_index += 1;
                deltas.push(Delta::ToolCall(ToolCallDelta {
                    index,
                    id,
                    name,
                    args_chunk,
                }));
            }
        }
    }

    // 结束行：done=true 携带 token 统计
    if chunk.get("done").and_then(Value::as_bool) == Some(true) {
        // Ollama 的 stop_reason 字段（部分版本支持）
        let stop_reason = chunk
            .get("done_reason")
            .and_then(Value::as_str)
            .map_or(StopReason::EndTurn, map_stop_reason);
        deltas.push(Delta::Stop(stop_reason));

        // token 统计（prompt_eval_count = input, eval_count = output）
        let input = usize_from_json(chunk.get("prompt_eval_count"));
        let output = usize_from_json(chunk.get("eval_count"));
        if input > 0 || output > 0 {
            deltas.push(Delta::Usage(Usage {
                input_tokens: input,
                output_tokens: output,
                cache_read: None,
                cache_write: None,
            }));
        }
    }

    deltas
}

/// Ollama `done_reason` → [`StopReason`]。
fn map_stop_reason(reason: &str) -> StopReason {
    match reason {
        "length" => StopReason::MaxTokens,
        "tools" => StopReason::ToolUse,
        // stop/load 与未知值统一映射为 EndTurn（Ollama 文档未定义其它取值）
        _ => StopReason::EndTurn,
    }
}

/// 从 JSON number 取 `usize`，缺失时返回 0。
fn usize_from_json(v: Option<&Value>) -> usize {
    v.and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(0)
}

#[cfg(test)]
#[path = "ollama_tests.rs"]
mod tests;
