//! # Hooks 抽象层
//!
//! `Hook` trait + `HookRegistry` trait + 10 类生命周期事件 + 输入输出 DTO。
//!
//! ## 10 类事件
//!
//! `SessionStart`/`UserPromptSubmit`/`PreToolUse`/`PostToolUse`/`PostToolUseFailure`/
//! `PreCompact`/`PostCompact`/`Stop`/`SubagentStop`/`PermissionRequest`。
//!
//! ## 与权限的关系
//!
//! `PreToolUse` Hook 在 `PermissionPolicy::check` **之后**运行，可把 `Ask` 升级为
//! `Allow`/`Deny`，但**不可**把内置黑名单的 `Deny` 改为 `Allow`（L0 不可覆盖，C-21）。

pub mod engine;
pub mod trait_def;

pub use engine::{
    HookRegistryImpl, ScanMcpInjection, ScriptHook, build_registry_from_config, builtin_hooks,
    decode_output, detect_prompt_injection, encode_input, map_exit_code,
};
pub use trait_def::{
    DispatchConfig, DispatchResult, Hook, HookDecision, HookError, HookEvent, HookInput,
    HookMatcher, HookOutput, HookRegistry, NoopHookRegistry, OnHookError, VerdictSerde,
};
