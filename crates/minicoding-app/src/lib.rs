//! # minicoding-app
//!
//! 统一应用宿主层（RFC-0002 Stage 3 合并自 `sdk` + `server` + `cli` + `tui`）：
//! - `sdk`：嵌入 API 与单一 Runtime 装配根；
//! - `server`：HTTP/SSE + NDJSON + ACP + LSP 多前端接入层（`serve` feature）；
//! - `cli`：命令行子命令与交互式 REPL；
//! - `tui`：`ratatui` 全屏终端交互界面（`tui` feature）。

pub mod cli;
pub mod sdk;
#[cfg(feature = "serve")]
pub mod server;
#[cfg(feature = "tui")]
pub mod tui;

pub use sdk::{Client, ClientBuilder, DeltaStream, InProcessSubagentRunner, SdkError};
