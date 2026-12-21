//! `FileChangeJournal` 实现：纯内存文件改动账本 + `/undo` 冲突检测。
//!
//! 实现 `core::journal::Journal` trait。`undo` 反向遍历 entry，逐文件恢复 `before`
//! 状态；恢复前比对当前文件内容与 `after`，不一致记入 `failed_files`（C-28 不强行
//! 覆盖）。`reset_to_initial` 清空 journal（回到会话启动状态）。
//!
//! 恢复路径经 `validate_restore_path` 校验，拒绝 `..` 越界（C-03/C-28）。
//!
//! 内存上限：账本最多保留 [`MAX_JOURNAL_ENTRIES`]（200）条 entry，
//! `record` 超限丢弃最旧条目——undo 仅保证最近 200 步。取舍是内存上限换
//! 语义边界：无界账本在长会话中持续增长直至耗尽内存，而交互式 /undo 的
//! 实际回溯窗口远小于该值。

use super::JournalError;
use minicoding_core::journal::{ChangeEntry, DiffEntry, FileChange, Journal, UndoReport};
use minicoding_core::otel::span_name;
use minicoding_core::provider::BoxFuture;
use std::sync::Mutex;
use tokio::fs;

/// journal entry 数上限：`record` 后超过此数即丢弃最旧条目。
///
/// 取舍见模块 doc；C-28 行为文档由主控统一收口。
const MAX_JOURNAL_ENTRIES: usize = 200;

/// 计算单条 `ChangeEntry` 的内存占用（近似：路径 + before/after 全文字节）。
fn entry_bytes(entry: &ChangeEntry) -> usize {
    entry
        .files
        .iter()
        .map(|f| {
            let path_len = f.path().as_str().len();
            path_len
                + match f {
                    FileChange::Written { before, after, .. } => {
                        before.as_ref().map_or(0, Vec::len) + after.len()
                    }
                    FileChange::Edited { before, after, .. } => before.len() + after.len(),
                    FileChange::Deleted { content, .. } | FileChange::Created { content, .. } => {
                        content.len()
                    }
                }
        })
        .sum::<usize>()
}

/// journal 总字节上限：此前仅按条数限 200——
/// 每条 entry 携带 `before`/`after` 全文（`fs.write` 整文件），会话触碰多 MB
/// 文件可占用数百 MB-RAM（"内存上限"文档承诺未兑现）。按字节预算收缩：
/// 32 MiB 足够覆盖交互式 `/undo` 回溯窗口，且防大文件改动撑爆内存。
const MAX_JOURNAL_BYTES: usize = 32 * 1024 * 1024;

/// 账本内部状态：条目列表、字节预算与工作目录锚点在同一互斥锁下原子维护。
struct JournalState {
    entries: Vec<ChangeEntry>,
    total_bytes: usize,
    workdir: Option<camino::Utf8PathBuf>,
}

/// 文件改动 journal（纯内存，不落盘，C-28）。
///
/// 容量双约束：列表长度 <= `MAX_JOURNAL_ENTRIES` 且累计字节 <= `MAX_JOURNAL_BYTES`，
/// 超限时从头部淘汰最旧条目。`workdir` 用于恢复路径越界校验。
pub struct FileChangeJournal {
    state: Mutex<JournalState>,
}

impl FileChangeJournal {
    /// 创建空 journal。
    #[must_use]
    pub fn new(workdir: Option<camino::Utf8PathBuf>) -> Self {
        Self {
            state: Mutex::new(JournalState {
                entries: Vec::new(),
                total_bytes: 0,
                workdir,
            }),
        }
    }

    /// 当前已记录的 entry 数（供测试与诊断用）。
    #[must_use]
    pub fn len(&self) -> usize {
        self.state.lock().map_or(0, |g| g.entries.len())
    }

    /// 是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Default for FileChangeJournal {
    fn default() -> Self {
        Self::new(None)
    }
}

impl Journal for FileChangeJournal {
    #[tracing::instrument(skip(self), fields(otel.name = span_name::JOURNAL_RECORD, journal.op = "record"))]
    fn record(&self, entry: ChangeEntry) -> BoxFuture<'_, Result<(), JournalError>> {
        Box::pin(async move {
            let new_entry_bytes = entry_bytes(&entry);
            let mut state = self
                .state
                .lock()
                .map_err(|e| JournalError::Conflict(format!("journal lock poisoned: {e}")))?;
            state.entries.push(entry);
            state.total_bytes = state.total_bytes.saturating_add(new_entry_bytes);
            let mut dropped = 0usize;
            while state.entries.len() > MAX_JOURNAL_ENTRIES || state.total_bytes > MAX_JOURNAL_BYTES
            {
                if state.entries.is_empty() {
                    break;
                }
                let removed = state.entries.remove(0);
                state.total_bytes = state.total_bytes.saturating_sub(entry_bytes(&removed));
                dropped += 1;
            }
            if dropped > 0 {
                tracing::debug!(
                    journal.dropped = dropped,
                    journal.bytes = state.total_bytes,
                    "journal exceeded capacity; dropped oldest entries"
                );
            }
            Ok(())
        })
    }

    #[tracing::instrument(skip(self), fields(otel.name = span_name::JOURNAL_UNDO, journal.op = "undo"))]
    fn undo(&self, steps: usize) -> BoxFuture<'_, Result<UndoReport, JournalError>> {
        Box::pin(async move {
            let steps = steps.max(1);
            let (to_undo, workdir): (Vec<ChangeEntry>, Option<camino::Utf8PathBuf>) = {
                let mut state = self
                    .state
                    .lock()
                    .map_err(|e| JournalError::Conflict(format!("journal lock poisoned: {e}")))?;
                let available = state.entries.len();
                let take = steps.min(available);
                if take == 0 {
                    return Err(JournalError::NoEntries);
                }
                let split_at = available - take;
                let taken = state.entries.split_off(split_at);
                let reclaimed: usize = taken.iter().map(entry_bytes).sum();
                state.total_bytes = state.total_bytes.saturating_sub(reclaimed);
                (taken, state.workdir.clone())
            };

            let mut report = UndoReport {
                undone_entries: to_undo.len(),
                ..Default::default()
            };

            let mut failed_entries: Vec<ChangeEntry> = Vec::new();
            for mut entry in to_undo.into_iter().rev() {
                let mut retry_changes: Vec<FileChange> = Vec::new();
                for change in entry.files.drain(..).rev() {
                    match restore_file(&change, workdir.as_ref()).await {
                        Ok(path) => report.restored_files.push(path),
                        Err(e) => {
                            let path = change.path().clone();
                            report.failed_files.push((path, e.to_string()));
                            retry_changes.push(change);
                        }
                    }
                }
                if !retry_changes.is_empty() {
                    // drain().rev() 逆序收集的失败项需反转为原始写入序，确保重试时仍按 LIFO 恢复
                    retry_changes.reverse();
                    entry.files = retry_changes;
                    failed_entries.push(entry);
                }
            }

            if !failed_entries.is_empty() {
                let mut state = self
                    .state
                    .lock()
                    .map_err(|e| JournalError::Conflict(format!("journal lock poisoned: {e}")))?;
                let mut restored: Vec<ChangeEntry> = failed_entries.into_iter().rev().collect();
                let readded: usize = restored.iter().map(entry_bytes).sum();
                let undone = report.undone_entries - restored.len();
                report.undone_entries = undone;
                state.entries.append(&mut restored);
                state.total_bytes = state.total_bytes.saturating_add(readded);
            }

            Ok(report)
        })
    }

    fn diff(&self) -> BoxFuture<'_, Result<Vec<DiffEntry>, JournalError>> {
        Box::pin(async move {
            let state = self
                .state
                .lock()
                .map_err(|e| JournalError::Conflict(format!("journal lock poisoned: {e}")))?;
            Ok(state
                .entries
                .iter()
                .map(|e| DiffEntry {
                    op_id: e.op_id.clone(),
                    prompt_snippet: e.prompt_snippet.clone(),
                    files: e.files.clone(),
                })
                .collect())
        })
    }

    fn reset_to_initial(&self) -> BoxFuture<'_, Result<(), JournalError>> {
        Box::pin(async move {
            let mut state = self
                .state
                .lock()
                .map_err(|e| JournalError::Conflict(format!("journal lock poisoned: {e}")))?;
            state.entries.clear();
            state.total_bytes = 0;
            Ok(())
        })
    }

    fn set_workdir(&self, workdir: camino::Utf8PathBuf) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.workdir = Some(workdir);
    }
}

/// 恢复单个文件到改动前状态（C-28 冲突检测）。
///
/// 恢复前比对当前文件内容与 `after`：
/// - 一致 → 恢复 `before`（写入旧内容 / 删除新建文件 / 恢复删除文件）；
/// - 不一致 → 返回 `JournalError::Conflict`（记入 `failed_files` 不强行覆盖）。
///
/// 路径经 `validate_restore_path` 校验，拒绝 `..` 越界（C-03/C-28）。
async fn restore_file(
    change: &FileChange,
    workdir: Option<&camino::Utf8PathBuf>,
) -> Result<camino::Utf8PathBuf, JournalError> {
    let path = change.path().clone();
    validate_restore_path(&path, workdir)?;
    // 拒绝符号链接目标——workdir 内文件被外部换成
    // 指向外部（如 ~/.ssh）的 symlink 且内容恰与 after 一致时，恢复写会穿透
    // symlink 出界。`symlink_metadata` 不跟随末段链接，词法校验
    // （validate_restore_path）无法发现这类替换。
    ensure_not_symlink(&path, workdir).await?;

    match change {
        FileChange::Written { before, after, .. } => {
            // 比对当前内容与 after
            verify_current_matches(&path, after).await?;
            match before {
                Some(old) => {
                    // 文件已存在，恢复旧内容
                    fs::write(path.as_std_path(), old).await?;
                }
                None => {
                    // before 为 None → 原本是新建，撤销时删除文件
                    match fs::remove_file(path.as_std_path()).await {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                            // 文件已不存在，视为已恢复（幂等）
                        }
                        Err(e) => return Err(JournalError::Io(e)),
                    }
                }
            }
        }
        FileChange::Edited { before, after, .. } => {
            verify_current_matches(&path, after).await?;
            fs::write(path.as_std_path(), before).await?;
        }
        FileChange::Created { content, .. } => {
            // Created 撤销 = 删除文件。先校验当前内容 == content（未被外部改）
            match fs::read(path.as_std_path()).await {
                Ok(current) => {
                    if current != *content {
                        return Err(JournalError::Conflict(format!(
                            "file {path} modified after creation, refusing to delete"
                        )));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // 文件已不存在，视为已恢复（幂等）
                    return Ok(path);
                }
                Err(e) => return Err(JournalError::Io(e)),
            }
            fs::remove_file(path.as_std_path()).await?;
        }
        FileChange::Deleted { content, .. } => {
            // Deleted 撤销 = 恢复文件。Deleted 的 after 状态是"文件不存在"。
            match fs::read(path.as_std_path()).await {
                Ok(_) => {
                    // 文件已存在 → 说明删除后被外部重建，冲突不强行覆盖
                    return Err(JournalError::Conflict(format!(
                        "file {path} recreated after deletion, refusing to overwrite"
                    )));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // 文件确实不存在，符合 after 状态，恢复 content
                }
                Err(e) => return Err(JournalError::Io(e)),
            }
            fs::write(path.as_std_path(), content).await?;
        }
    }
    Ok(path)
}

/// 校验当前文件内容与 `after` 一致（冲突检测核心，C-28）。
///
/// 文件不存在时：`after` 为空视为一致（删除操作的 after 状态）；否则冲突。
async fn verify_current_matches(
    path: &camino::Utf8PathBuf,
    after: &[u8],
) -> Result<(), JournalError> {
    match fs::read(path.as_std_path()).await {
        Ok(current) => {
            if current.as_slice() == after {
                Ok(())
            } else {
                Err(JournalError::Conflict(format!(
                    "file {path} modified externally, refusing to overwrite"
                )))
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // 文件不存在：after 为空则一致（删除态），否则冲突
            if after.is_empty() {
                Ok(())
            } else {
                Err(JournalError::Conflict(format!(
                    "file {path} missing, expected content present"
                )))
            }
        }
        Err(e) => Err(JournalError::Io(e)),
    }
}

/// 拒绝恢复路径中**任何**组件为符号链接（升级）。
///
/// 原实现仅检查末段（`symlink_metadata` 不跟随末段链接，见 `restore_file` 内注释）；
/// 中段目录若为指向外部的符号链接（如 `workdir/link/secret.txt`，`link`→`~/.ssh`），
/// 恢复写会穿透中段链接出界（C-03/C-28 逃逸）。逐组件检查每个前缀，任一组件是
/// 符号链接即拒绝。某前缀不存在时后续更深组件必不存在（无 symlink 风险），提前
/// 返回通过（对应 `Deleted` 变体的"文件不存在"幂等恢复路径）。
async fn ensure_not_symlink(
    path: &camino::Utf8PathBuf,
    workdir: Option<&camino::Utf8PathBuf>,
) -> Result<(), JournalError> {
    // 校验范围限定在用户可控路径（CI 修复：macOS 上 `/tmp`、`/var` 是系统级
    // symlink——`/tmp`→`/private/tmp`、`/var`→`/private/var`——journal 记录的是
    // workdir 内文件，遍历组件时把系统路径当 symlink 误判为 PathEscaped 导致
    // undo 全挂）。有 workdir 时只检查 workdir 之后的组件；无 workdir（测试/
    // 兜底）时跳过根与根下第一级（系统挂载点所在层）。
    let skip = if path.is_absolute() {
        match workdir {
            Some(wd) if wd.is_absolute() && path.starts_with(wd) => wd.components().count(),
            _ => 2, // RootDir + 根下第一级（系统挂载点 /tmp、/var 等）
        }
    } else {
        0 // 相对路径全组件检查
    };
    let mut prefix = camino::Utf8PathBuf::new();
    for (i, comp) in path.components().enumerate() {
        prefix.push(comp.as_str());
        if i < skip {
            continue;
        }
        match fs::symlink_metadata(prefix.as_std_path()).await {
            Ok(md) if md.file_type().is_symlink() => {
                return Err(JournalError::PathEscaped(format!(
                    "{prefix} is a symbolic link; refusing to restore through it"
                )));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(JournalError::Io(e)),
        }
    }
    Ok(())
}

/// 校验恢复路径不越界（C-03/C-28）。
///
/// 拒绝包含 `..` 的路径段逃逸（绝对路径不受限，因为 fs 工具写入时已校验过 workdir；
/// journal 恢复的是已记录的合法路径，此处只防 `..` 注入）。若提供 `workdir`，相对
/// 路径会规范化后检查是否仍在 workdir 下。
fn validate_restore_path(
    path: &camino::Utf8PathBuf,
    workdir: Option<&camino::Utf8PathBuf>,
) -> Result<(), JournalError> {
    // 拒绝任何 `..` 段（保守：即使合法的 `a/../b` 也拒绝，因为 journal 记录的
    // 应是已规范化的路径）
    for comp in path.components() {
        if comp.as_str() == ".." {
            return Err(JournalError::PathEscaped(path.to_string()));
        }
    }
    // 若有 workdir：组件级前缀包容检查（升级——
    // ①字符串 starts_with 有 `/tmp/abc` vs `/tmp/abc-evil` 边界误判；
    // ②原实现仅覆盖相对路径，绝对路径完全绕过包容检查）
    if let Some(wd) = workdir {
        let joined = if path.is_relative() {
            wd.join(path)
        } else {
            path.clone()
        };
        let wd_components: Vec<_> = wd.components().collect();
        let joined_components: Vec<_> = joined.components().collect();
        if joined_components.len() < wd_components.len()
            || joined_components[..wd_components.len()] != wd_components[..]
        {
            return Err(JournalError::PathEscaped(path.to_string()));
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "journal_impl_tests.rs"]
mod tests;
