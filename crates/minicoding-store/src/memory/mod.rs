//! # 记忆与技能存储子模块
//!
//! 实现 `minicoding_core::memory::ProjectDocLoader`、`SkillStore` 与基于 SQLite 的跨会话记忆（`AutoMemory`）。
//!
//! 职责：SQLite `state.db::auto_memories` 单一真相源（首次空表自动幂等迁入历史 `long_term.md` / `auto.index.json`，
//! 不再写 `auto.md`）、`AGENTS.md` 分层加载、FTS5 BM25 检索与 `<auto_memory>` 边界注入。
//!
//! 详见 `docs/data-model.md`。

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
