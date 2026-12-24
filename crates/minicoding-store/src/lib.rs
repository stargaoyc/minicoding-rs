//! # minicoding-store
//!
//! 统一持久化与记忆存储层（合并自原 `minicoding-storage` 与 `minicoding-memory`）：
//! - 会话日志、事件流、快照与审计日志（唯一必选 SQLite WAL + FTS5 核心，`StorageBundle`）；
//! - 历史 JSONL 仅保留最小只读迁移读取器（`LegacyJsonlReader` + `migrate_jsonl_to_sqlite`，供显式 `minicoding session migrate` 一次性导入）与导出器（`export_session_jsonl` / `export_session_md`）；
//! - 统一 SQLite `AutoMemory`、`AGENTS.md` 分层加载与 `SKILL.md` 技能存储。

mod bundle;
mod checkpoint;
mod export;
mod legacy_jsonl;
pub mod memory;
mod replay;
pub mod sqlite;

pub use bundle::StorageBundle;
pub use checkpoint::ShadowGitCheckpointStore;
pub use export::{ExportFormat, export_session_jsonl, export_session_md};
pub use legacy_jsonl::LegacyJsonlReader;
pub use memory::{
    AutoCategory, AutoMemory, AutoMemoryContributor, DiskSkillStore, MemoryRetrieval,
    ProjectDocLoader, ProjectDocLoaderImpl, auto, auto_contributor, find_project_doc,
    find_repo_root, global_agents_path, inject, inject_auto_memory, inject_project_doc,
    inject_project_doc_sync, project_doc, retrieval, skills,
};
pub use replay::{ReplayError, ReplayedSession, replay_session_state, session_from_messages};
pub use sqlite::{
    MemoryHit, MigrationReport, SqliteStore, TransactionEffects, migrate_jsonl_to_sqlite,
};
