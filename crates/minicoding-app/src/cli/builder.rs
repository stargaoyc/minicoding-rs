//! Runtime 组装（委托 `crate::sdk::builder`，保持兼容 re-export）。

pub use crate::sdk::builder::{
    SessionLoadMode, build_runtime, build_runtime_fail_closed,
    build_runtime_fail_closed_with_ephemeral,
};
