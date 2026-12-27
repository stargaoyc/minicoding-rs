//! Policy 抽象与内置策略引擎（含零依赖纯 Rust Shell AST 安全分析、脱敏与路径沙箱）。

pub mod engine;
pub mod persist;
pub mod project_rules;
mod r#trait;

pub use engine::{
    ApprovalMode, AutoApprovePrompter, BuiltinPolicy, CallbackPrompter, InteractivePrompter,
    NonInteractivePrompter, PathSandboxError, Preset, ReplayPolicy, TuiPrompter, is_sensitive_path,
    is_shell_command_blacklisted, is_under, redact, resolve_under,
};
pub use persist::PolicyPersist;
pub use project_rules::ProjectPermissions;
pub use r#trait::{
    Decision, NoopPolicy, NoopPrompter, PermissionContext, PermissionMode, PermissionPolicy,
    PermissionPrompt, PermissionPrompter, PlanModeController, PlanModeSnapshot, PreApprovedPrompt,
    PromptOption, Risk, TuiPermissionRequest, Verdict,
};
