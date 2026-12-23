//! # minicoding-memory
//!
//! 记忆实现：实现 `core::memory::ProjectDocLoader` 与 SQLite 统一跨会话记忆（`AutoMemory`）。
//!
//! 职责：SQLite `auto_memories` 统一跨会话记忆（历史 `long_term.md` / `auto.index.json` 自动一次性迁移 + `auto.md` 只读导出）、
//! `AGENTS.md` 分层加载与记忆注入 system 段。
//!
//! 设计要点：
//! - 单一真相源：条目主存储恒为 `state.db::auto_memories`，`auto.md` 仅为只读导出视图；
//! - 指令性内容检测：含指令性规范文本时降级 `Ask`（防绕过 C-23 / C-27）。
//!
//! 详见 `docs/modules.md` §4、`docs/design.md` §8。

pub mod auto;
pub mod auto_contributor;
pub mod inject;
pub mod project_doc;
pub mod retrieval;
pub mod skills;

pub use auto::{AutoCategory, AutoMemory};
pub use auto_contributor::AutoMemoryContributor;
pub use inject::inject_auto_memory;
pub use minicoding_core::memory::ProjectDocLoader;
pub use project_doc::{
    ProjectDocLoaderImpl, find_project_doc, find_repo_root, global_agents_path, inject_project_doc,
    inject_project_doc_sync,
};
pub use retrieval::MemoryRetrieval;
pub use skills::DiskSkillStore;
