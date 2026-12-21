//! 上下文管理实现：实现 `core::context::ContextManager` trait。
//!
//! - `SimpleContextManager`：仅持有消息列表与系统提示词，无压缩（测试/降级用）；
//! - `ContextManagerImpl`：注入 `Tokenizer` 与 `TokenBudget`，驱动正交 V2 压缩管道、熔断与增量摘要。

mod budget;
mod compress;
mod manager;
mod simple;

pub use budget::TokenBudget;
pub use compress::{
    CircuitBreaker, CircuitBreakerConfig, CompactionPhase, CompressResult, MaskConfig, StateKeep,
    SummarizeConfig, compress_pipeline, compress_pipeline_with_options, mask_old_observations,
    summarize_with_fallback, summarize_with_fallback_focus,
};
pub use manager::ContextManagerImpl;
pub use simple::SimpleContextManager;
