//! MCP client trait 与配置抽象（实现位于 `minicoding-tools::mcp`，基于 `rmcp`）。
//!
//! 外部 MCP server 暴露的工具统一命名为 `mcp__<server>__<tool>` 并注册进 `ToolRegistry`，
//! 权限规则与 Hook 匹配器支持通配匹配；异步方法返回 `BoxFuture` 保证 `dyn` 兼容。

mod trait_def;

pub use trait_def::{McpClient, McpScope, McpServerConfig, McpTransport, NoopMcpClient, ToolHint};

/// MCP 错误已在 `model::error` 定义，此处复用（与 `storage::StorageError` 同模式）。
pub type McpError = crate::model::McpError;
