//! Context 抽象与正交 V2 压缩引擎实现。

pub mod engine;
mod r#trait;

pub use engine::{
    CircuitBreaker, CircuitBreakerConfig, CompactionPhase, CompressResult, ContextManagerImpl,
    MaskConfig, SimpleContextManager, StateKeep, SummarizeConfig, TokenBudget, compress_pipeline,
    compress_pipeline_with_options, mask_old_observations, message_weight, summarize_with_fallback,
    summarize_with_fallback_focus,
};
pub use r#trait::{CompactionSummary, ContextBreakdown, ContextManager, ContextSnapshot};
