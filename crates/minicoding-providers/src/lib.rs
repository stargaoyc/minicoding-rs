//! # minicoding-providers
//!
//! LLM Provider 实现：实现 `core::provider::LlmProvider`/`Tokenizer` trait。
//!
//! 支持 `OpenAI` 兼容、`Anthropic`、`Ollama` 三类 provider，每个 provider 内部统一返回
//! `BoxStream<Result<Delta>>`，转换逻辑隔离。
//!
//! ## 设计要点
//!
//! - **密钥安全**：密钥从环境变量、`OS keyring` 或 `config.toml`（`env:` 引用优先）读取，
//!   日志中密钥脱敏（前 4 字符 + `***`）；
//! - **`TLS` rustls**：使用 `reqwest` + `rustls-tls`，避免系统 OpenSSL 依赖；
//! - **重试与超时**：在 `common::retry` 统一实现（指数退避、429 Retry-After），装饰器
//!   包裹 stream；
//! - **`SSE` 解析**：`common::sse` 处理流式响应边界（分片、空 data、`[DONE]`）。
//!
//! 详见 `docs/modules.md` §10、`docs/design.md` §4。

mod anthropic;
pub mod catalog_sync;
mod common;
mod ollama;
mod openai;
mod openai_responses;
mod tokenizer;

pub use anthropic::{AnthropicProvider, ApproxTokenizer, PROVIDER_ID as ANTHROPIC_PROVIDER_ID};
pub use catalog_sync::{
    CatalogSyncReport, DEFAULT_MODELS_CATALOG_URL, fetch_remote_catalog,
    merge_and_save_local_models, parse_models_dev_payload,
};
pub use common::{
    CredentialResolver, FallbackConfig, FallbackProvider, ModelRole, NdjsonStream, RetryConfig,
    RetryProvider, RoleRouter, TransformConfig, apply_request_transforms, coalesce_adjacent_roles,
    is_reasoning_model_name, sanitize_single_tool_call_id, sanitize_tool_call_ids,
    strip_unsupported_reasoning_params,
};
pub use ollama::{
    DEFAULT_API_BASE as OLLAMA_DEFAULT_API_BASE, OllamaProvider, PROVIDER_ID as OLLAMA_PROVIDER_ID,
};
pub use openai::{OpenAiProvider, PROVIDER_ID};
pub use openai_responses::{OpenAiResponsesProvider, PROVIDER_ID as OPENAI_RESPONSES_PROVIDER_ID};
pub use tokenizer::{TiktokenKind, TiktokenTokenizer};
