//! Shadow Git 检查点与会话树回溯契约（RFC-0003 Stage 4）。
//!
//! 弥补纯内存 `FileChangeJournal` 无法追踪 `shell.run` 改动与跨重启丢失的盲区：
//! - 每次 turn 开始前由独立 Shadow Git 仓库捕获工作区 `tree_sha`（绝不触碰用户 `.git`）；
//! - 相同 `tree_sha` 自动去重；
//! - `/rewind` 支持仅回滚代码、仅回滚对话、或代码+对话同步回溯，并在回滚前自动保存
//!   当前状态供 `/redo-rewind` 无损恢复。

use crate::model::{JournalError, SessionId};
use crate::provider::BoxFuture;
use camino::Utf8Path;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

/// 检查点唯一标识（ULID）。
pub type CheckpointId = String;

/// 回溯模式：可按需只撤代码、只撤对话，或同步回溯。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RewindMode {
    CodeOnly,
    ConversationOnly,
    #[default]
    Both,
}

/// 单条工作区与会话树检查点元数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointRecord {
    pub id: CheckpointId,
    pub session_id: SessionId,
    pub turn_index: u32,
    /// 创建快照时用户仓库所处分支（非 git 仓库时为 `None`）；恢复前强校验防误覆写。
    pub branch: Option<String>,
    /// 独立 Shadow Git 仓库生成的树对象 SHA-1。
    pub tree_sha: String,
    /// 快照时刻会话中的消息条数（用于 `ConversationOnly` / `Both` 同步裁剪）。
    pub message_count: usize,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

/// `/rewind` 或 `/redo-rewind` 执行结果报告。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RewindReport {
    pub checkpoint_id: CheckpointId,
    pub tree_sha: String,
    pub restored_message_count: usize,
    pub mode: RewindMode,
    pub redo_available: bool,
}

/// 独立工作区检查点存储 trait（`dyn` 兼容）。
pub trait CheckpointStore: Send + Sync {
    /// 捕获当前工作区快照；若与同会话最近一条快照的 `tree_sha` 完全一致则去重返回 `Ok(None)`。
    fn capture(
        &self,
        session_id: &SessionId,
        workdir: &Utf8Path,
        turn_index: u32,
        message_count: usize,
    ) -> BoxFuture<'_, Result<Option<CheckpointRecord>, JournalError>>;

    /// 回溯最近 `steps` 个检查点（执行前自动保存当前状态供 `redo_rewind` 恢复）。
    fn rewind(
        &self,
        session_id: &SessionId,
        workdir: &Utf8Path,
        steps: usize,
        mode: RewindMode,
    ) -> BoxFuture<'_, Result<RewindReport, JournalError>>;

    /// 撤销最近一次 `rewind`，恢复回滚前自动保存的工作区与对话快照。
    fn redo_rewind(
        &self,
        session_id: &SessionId,
        workdir: &Utf8Path,
    ) -> BoxFuture<'_, Result<RewindReport, JournalError>>;

    /// 列出指定会话的检查点历史（按时间升序）。
    fn list(
        &self,
        session_id: &SessionId,
    ) -> BoxFuture<'_, Result<Vec<CheckpointRecord>, JournalError>>;

    /// 计算会话自首个检查点以来至当前工作区的持久化文件差异（同时覆盖 `fs.*` 与 `shell.run` 改动，经 C-04 脱敏）。
    ///
    /// 默认返回空列表；[`ShadowGitCheckpointStore`] 通过 `git diff-tree` 提供跨重启持久化差异视图。
    fn diff_session(
        &self,
        _session_id: &SessionId,
        _workdir: &Utf8Path,
    ) -> BoxFuture<'_, Result<Vec<crate::journal::DiffEntry>, JournalError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}

/// 无操作检查点存储（测试或禁用时的安全默认兜底）。
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopCheckpointStore;

impl CheckpointStore for NoopCheckpointStore {
    fn capture(
        &self,
        _session_id: &SessionId,
        _workdir: &Utf8Path,
        _turn_index: u32,
        _message_count: usize,
    ) -> BoxFuture<'_, Result<Option<CheckpointRecord>, JournalError>> {
        Box::pin(async { Ok(None) })
    }

    fn rewind(
        &self,
        _session_id: &SessionId,
        _workdir: &Utf8Path,
        _steps: usize,
        _mode: RewindMode,
    ) -> BoxFuture<'_, Result<RewindReport, JournalError>> {
        Box::pin(async { Err(JournalError::NoEntries) })
    }

    fn redo_rewind(
        &self,
        _session_id: &SessionId,
        _workdir: &Utf8Path,
    ) -> BoxFuture<'_, Result<RewindReport, JournalError>> {
        Box::pin(async { Err(JournalError::NoEntries) })
    }

    fn list(
        &self,
        _session_id: &SessionId,
    ) -> BoxFuture<'_, Result<Vec<CheckpointRecord>, JournalError>> {
        Box::pin(async { Ok(Vec::new()) })
    }
}
