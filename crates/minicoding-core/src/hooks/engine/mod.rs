//! Hooks 实现：实现 `core::hooks::Hook`/`HookRegistry` trait。
//!
//! 职责：`Hook` 注册与串行聚合、`ScriptHook` 适配器（外部可执行 + JSON over stdio）、
//! 内置供应链安全 Hook `ScanMcpInjection`（其余示例 Hook 以声明式 `hooks.json` 模板形式见文档）。

mod builtin;
mod dispatch;
mod protocol;
mod registry;
mod script;

pub use builtin::{ScanMcpInjection, builtin_hooks, detect_prompt_injection};
pub use protocol::{decode_output, encode_input, map_exit_code};
pub use registry::{HookRegistryImpl, build_registry_from_config};
pub use script::ScriptHook;
