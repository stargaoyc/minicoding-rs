//! # minicoding-tools
//!
//! 内置工具集合与扩展适配层（L2，仅单向依赖 `minicoding-core`）。
//!
//! 提供文件系统（`fs.*`，含 Hashline 行寻址）、受沙箱约束的终端命令（`shell.*`）、
//! 受 SSRF 防护的网络工具（`web.*`）、Git 工具（`git.diff`/`git.apply`）、
//! 离线代码骨架与符号索引（`repo.map`）、Agent 侧 LSP Client 与写后诊断中间件（`lsp.*`）、
//! 任务与子代理编排（`task.*`）、Plan 控制（`plan.*`）、Worktree 隔离、记忆与技能工具，
//! 以及 MCP Client 工具包装（`mcp__*`）。
//!
//! ## 设计要点
//!
//! - **路径沙箱**：统一经 `util::resolve_path` 委托 `minicoding_core::policy::resolve_under` 校验（C-03）；
//! - **OS 沙箱注入**：`shell.*` / `git.apply` 从 `ToolContext` 获取 `SandboxDriver` 与 `SandboxPolicy`（C-22）；
//! - **状态机与权限边界**：`task.*` 强制单向状态机与成环检测（C-31）；`plan.exit` 须经人工确认（C-25）；
//! - **供应链与输出边界**：所有外部工具输出经 C-04 脱敏、C-05 边界转义与 C-07 体积截断。
//!
//! 详见 `docs/architecture.md` 与 `docs/security.md`。

mod fs;
mod git;
#[cfg(feature = "lsp-client")]
pub mod lsp;
mod memory;
mod plan;
pub mod repo_map;
mod shell;
mod skills;
pub mod symbol_index;
mod task;
mod ui;
mod util;
mod worktree;

#[cfg(feature = "mcp")]
pub mod mcp;
#[cfg(feature = "web")]
mod web;

pub use fs::{
    FsDelete, FsEdit, FsGlob, FsGrep, FsList, FsMultiEdit, FsRead, FsWrite, is_sensitive_path,
    register_readonly_tools, register_write_tools,
};
pub use git::{GitApply, GitDiff, register_git_tools};
pub use memory::{
    AutoMemoryReader, AutoMemoryWriter, InMemoryAutoMemory, MemoryCategory, MemoryRead,
    MemoryWrite, MemoryWriteTarget, register_memory_tools,
};
pub use plan::{PlanExit, register_plan_tools};
pub use repo_map::{RepoMapTool, build_repo_map, register_repo_map_tool};
pub use shell::{
    BackgroundShellStatus, BackgroundShellStore, InMemoryBackgroundShellStore, ShellBackground,
    ShellKill, ShellOutput, ShellRun, register_shell_tools,
};
pub use skills::{SkillList, SkillRead, register_skill_tools};
pub use symbol_index::{
    SymbolEntry, SymbolReference, extract_file_symbols, find_definitions, find_references,
    identifier_at_position, refresh_workspace_symbols, search_symbols,
};
pub use task::{
    InMemoryTaskStore, TaskCreate, TaskList, TaskPatch, TaskSpawn, TaskStore, TaskUpdate,
    register_spawn_tool, register_task_tools, register_task_tools_with_store,
};
pub use ui::{UiAsk, register_ui_tools};
pub use util::{ensure_dir, resolve_path, truncate_output};
pub use worktree::WorktreeSubagentRunner;

#[cfg(feature = "web")]
pub use web::{WebFetch, WebSearch, register_web_tools};

#[cfg(feature = "lsp-client")]
pub use lsp::{
    LspClientManager, LspDefinitionTool, LspDiagnostic, LspDiagnosticsMiddleware,
    LspDiagnosticsTool, LspReferencesTool, LspServerSpec, LspShutdownGuard, LspSymbolsTool,
    register_lsp_tools,
};
