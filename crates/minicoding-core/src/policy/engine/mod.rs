//! # 权限策略引擎
//!
//! 实现 `minicoding_core::policy::PermissionPolicy` / `PermissionPrompter` 与纯 Rust Shell AST 分析。
//!
//! 职责：副作用分级、不可覆盖 L0 黑名单、`ApprovalMode`/`Preset` 解析、项目与用户规则、
//! 各 `Prompter` 实现（`Interactive`/`NonInteractive`/`Tui`/`Callback`）、凭证脱敏与应用层路径沙箱。
//!
//! 详见 `docs/security.md` 与 `docs/rules.md`。

mod builtin;
mod mode;
mod patch_rules;
mod path_sandbox;
mod prompter;
mod redact;
mod replay;
pub(crate) mod shell_ast;
mod tui;

pub use builtin::BuiltinPolicy;
pub use mode::{ApprovalMode, Preset};
pub use path_sandbox::{PathSandboxError, is_under, resolve_under};
pub use prompter::{
    AutoApprovePrompter, CallbackPrompter, InteractivePrompter, NonInteractivePrompter,
};
pub use redact::{is_sensitive_path, redact};
pub use replay::ReplayPolicy;
pub use tui::TuiPrompter;

/// 判断一条 shell 命令文本或脚本内容是否命中 L0 Shell AST 安全黑名单（供跨 crate 钩子守卫复用）。
#[must_use]
pub fn is_shell_command_blacklisted(command: &str) -> bool {
    shell_ast::shell_hits_blacklist(&serde_json::json!({ "command": command }))
}
