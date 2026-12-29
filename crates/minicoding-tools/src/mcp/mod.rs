//! # MCP Client 模块
//!
//! 基于官方 `rmcp` SDK 实现 `minicoding_core::mcp::McpClient`，支持 stdio 子进程与
//! Streamable HTTP 传输（含 SSRF 守卫、只读调用 inflight 合并与可选 SHA-256 二进制锁定）。
//!
//! ## 模块结构
//!
//! - `client::RmcpClient`：`McpClient` 实现（进程池、凭证白名单隔离、启动/调用超时与并发优雅关闭）；
//! - `client::McpToolWrapper`：将远程 MCP 工具包装为本地 `Tool` 注册进 `ToolRegistry`（按需经 `tool.search` 展开）；
//! - `naming`：`mcp__<server>__<tool>` 命名规范化与解析；
//! - `approval`：项目级 `.minicoding/mcp.json` 首次审批与指纹持久化（`mcp_choices.toml`，C-24）。
//!
//! ## 设计要点
//!
//! - **工具命名**：统一采用 `mcp__<server>__<tool>`，与权限规则通配匹配及 `ScanMcpInjection` 安全 Hook 兼容；
//! - **project 作用域审批**：首次遇到含 `.minicoding/mcp.json` 的仓库时逐个 server 审批（C-24）；
//! - **凭证隔离**：stdio 子进程经 `SAFE_ENV_WHITELIST` 过滤，不继承宿主 API Key（C-04）；
//! - **`required` 语义**：`required = true` 的 server 启动失败时 fail-closed 拒绝启动；默认仅告警跳过。
//!
//! 详见 `docs/security.md` 与 `docs/architecture.md`。

pub mod approval;
pub mod client;
pub mod config;
pub mod naming;

pub use approval::{
    ApprovalState, ChoicesStore, FileChoicesStore, check_project_scope_approval,
    list_project_choices, reset_project_choices, set_project_approval,
};
pub use client::{McpToolWrapper, RmcpClient};
pub use config::load_all_configs;
pub use naming::{is_mcp_tool, mcp_tool_name, parse_mcp_tool_name};
