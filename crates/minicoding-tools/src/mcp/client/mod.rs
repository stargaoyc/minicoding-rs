//! MCP client 实现模块（基于 `rmcp`）。
//!
//! - `rmcp`：`RmcpClient` 实现 `McpClient` trait（stdio/HTTP 传输 + 进程池 + 凭证隔离）；
//! - `wrapper`：`McpToolWrapper` 把远程工具包装为本地 `Tool`。
//!
//! 详见 `docs/security.md` 与 `docs/rules.md` C-24。

pub mod rmcp;
pub mod wrapper;

pub use rmcp::RmcpClient;
pub use wrapper::McpToolWrapper;
