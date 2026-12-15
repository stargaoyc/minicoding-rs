//! 测试支撑（仅 `cfg(test)` 编入测试二进制）。
//!
//! 复用 crate 级统一 `crate::test_env::{ENV_LOCK, EnvGuard}`，确保 `server` 与 `cli`
//! 所有涉及 `MINICODING_HOME` 的测试严格串行，无跨模块并发竞态。

pub use crate::test_env::{ENV_LOCK, EnvGuard};
