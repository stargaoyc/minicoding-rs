//! 交互会话模式（REPL）。
//!
//! `--session` 触发的多轮对话循环，见 `interactive` 模块。

mod interactive;
mod markdown;

pub use interactive::run_interactive_session;
