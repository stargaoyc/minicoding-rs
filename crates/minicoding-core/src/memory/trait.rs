//! `ProjectDocLoader` trait（见 `api.md` §3、`design.md` §8）。
//!
//! 跨会话记忆已统一收口至 `minicoding-store::AutoMemory`（SQLite `state.db::auto_memories` 单一真相源）；
//! 本模块仅保留 `AGENTS.md` 项目规范加载器抽象。

use crate::model::MemoryError;
use crate::provider::BoxFuture;

/// 项目文档加载器 trait（AGENTS.md 分层加载，见 `design.md` §8.6）。
///
/// 从 `repo_root` 到 `cwd` 逐级加载项目文档（`AGENTS.md`/override/fallback），
/// 拼接为单一字符串注入 system 段。`AGENTS.md` 不可被 Agent 自主编辑（C-23，
/// 由工具层 `Verdict::Ask` 强制）。
///
/// `dyn` 兼容。
pub trait ProjectDocLoader: Send + Sync {
    /// 从 `repo_root` 到 `cwd` 逐级加载并拼接项目文档，超限时静默截断。
    ///
    /// # Errors
    /// IO 失败或路径不可解析时返回 `MemoryError`。
    fn load(&self) -> BoxFuture<'_, Result<String, MemoryError>>;
}
