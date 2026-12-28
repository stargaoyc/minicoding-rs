//! # minicoding-providers
//!
//! LLM Provider 实现：实现 `core::provider::LlmProvider`/`Tokenizer` trait。
//!
//! 统一采用纯 `OpenAI` 协议栈（`/v1/chat/completions` 与 `/v1/responses`），
//! 覆盖 `OpenAI` 官方、`DeepSeek` / `OpenRouter` / `LiteLLM` 等兼容网关，以及本机环回免鉴权的
//! Ollama (`/v1`) / vLLM / LM Studio。
//!
//! ## 设计要点
//!
//! - **密钥安全**：密钥从环境变量、`OS keyring` 或 `config.toml`（`env:` 引用优先）读取，
//!   日志中密钥脱敏（前 4 字符 + `***`）；本机环回端点免密钥且绝不泄漏宿主 `OPENAI_API_KEY`；
//! - **`TLS` rustls**：使用 `reqwest` + `rustls-tls`，避免系统 OpenSSL 依赖；
//! - **重试与超时**：在 `common::retry` 统一实现（指数退避、429 Retry-After），装饰器
//!   包裹 stream；
//! - **`SSE` 解析**：`common::sse` 处理流式响应边界（分片、空 data、`[DONE]`）。
//!
//! 详见 `docs/modules.md` §10、`docs/design.md` §4。

pub mod catalog_sync;
mod common;
mod openai;
mod openai_responses;
mod tokenizer;

pub use catalog_sync::{
    CatalogSyncReport, DEFAULT_MODELS_CATALOG_URL, fetch_remote_catalog,
    merge_and_save_local_models, parse_models_dev_payload, parse_openai_models_response,
    probe_openai_models,
};
pub use common::{
    CredentialResolver, FallbackConfig, FallbackProvider, ModelRole, RetryConfig, RetryProvider,
    RoleRouter, TransformConfig, apply_request_transforms, coalesce_adjacent_roles,
    is_loopback_api_base, is_reasoning_model_name, sanitize_single_tool_call_id,
    sanitize_tool_call_ids, strip_unsupported_reasoning_params,
};
pub use openai::{OpenAiProvider, PROVIDER_ID};
pub use openai_responses::{OpenAiResponsesProvider, PROVIDER_ID as OPENAI_RESPONSES_PROVIDER_ID};
pub use tokenizer::{TiktokenKind, TiktokenTokenizer};
