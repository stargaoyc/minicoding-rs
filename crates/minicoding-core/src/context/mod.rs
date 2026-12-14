//! Context 抽象与 4 级压缩引擎实现。

pub mod engine;
mod r#trait;

pub use engine::{
    CircuitBreaker, CircuitBreakerConfig, CompressResult, ContextManagerImpl, SimpleContextManager,
    StateKeep, SummarizeConfig, TokenBudget, compress_pipeline, message_weight,
    summarize_with_fallback,
};
pub use r#trait::{ContextManager, ContextSnapshot};
