//! # minicoding-cli（lib）
//!
//! CLI 业务逻辑模块。`bin/cli.rs` 仅负责参数解析与退出码，所有子命令与交互式 REPL
//! 逻辑在此暴露，便于 `minicoding-tui` 等同层入口复用统一 `Runtime` 装配链路。
//!
//! 详见 `docs/architecture.md`。

pub mod builder;
pub mod commands;
pub mod cred;
pub mod prompter;
pub mod session;
