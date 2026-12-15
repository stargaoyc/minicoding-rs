//! 独立 Shadow Git 检查点实现（`ShadowGitCheckpointStore`，RFC-0003 Stage 4）。
//!
//! 安全与隔离不变量：
//! - 绝不触碰用户工作区内的 `.git`（所有对象与索引全部隔离在 `~/.minicoding/checkpoints/<workdir_hash>/`）；
//! - 自动排除 `.git`、`target`、`node_modules` 等元数据与重构建目录；
//! - **Tree SHA 去重**：若新 `tree_sha` 与该会话最近一条快照一致，直接跳过写入；
//! - **分支安全守卫**：记录快照时捕获当前 `HEAD` 分支，若用户已切换至其他分支则 fail-closed 拒绝回溯；
//! - **无损 Redo 栈**：回溯前自动记录当前状态，支持 `/redo-rewind` 恢复。

use camino::{Utf8Path, Utf8PathBuf};
use minicoding_core::journal::{
    CheckpointRecord, CheckpointStore, JournalError, RewindMode, RewindReport,
};
use minicoding_core::model::SessionId;
use minicoding_core::paths;
use minicoding_core::provider::BoxFuture;
use minicoding_core::tool::SAFE_ENV_WHITELIST;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use time::OffsetDateTime;

/// 单会话保留的最大检查点数（C-07 防无界增长）。
const MAX_CHECKPOINTS_PER_SESSION: usize = 64;

/// Shadow Git 排除路径规范（永不纳入用户 `.git` 或大型构建产物）。
const SHADOW_EXCLUDES: &[&str] = &[
    ":!.git",
    ":!.hg",
    ":!.svn",
    ":!target",
    ":!node_modules",
    ":!.venv",
    ":!dist",
];

#[derive(Default)]
struct SessionCheckpointState {
    history: Vec<CheckpointRecord>,
    redo_stack: Vec<CheckpointRecord>,
}

/// 基于独立 Shadow Git 裸仓库的工作区检查点存储。
#[derive(Clone)]
pub struct ShadowGitCheckpointStore {
    root_dir: Utf8PathBuf,
    sessions: Arc<Mutex<HashMap<SessionId, SessionCheckpointState>>>,
}

impl std::fmt::Debug for ShadowGitCheckpointStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShadowGitCheckpointStore")
            .field("root_dir", &self.root_dir)
            .finish_non_exhaustive()
    }
}

impl ShadowGitCheckpointStore {
    /// 使用默认目录 `~/.minicoding/checkpoints` 构造检查点存储。
    ///
    /// # Errors
    /// 无法解析 home 目录时返回 `JournalError::Io`。
    pub fn open_default() -> Result<Self, JournalError> {
        let root = paths::checkpoints_dir().map_err(JournalError::Io)?;
        Ok(Self::with_root(root))
    }

    /// 使用显式根目录构造检查点存储（测试隔离用）。
    #[must_use]
    pub fn with_root(root_dir: Utf8PathBuf) -> Self {
        Self {
            root_dir,
            sessions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn shadow_repo_dir(&self, workdir: &Utf8Path) -> Utf8PathBuf {
        let canon = std::fs::canonicalize(workdir.as_std_path())
            .ok()
            .and_then(|p| Utf8PathBuf::from_path_buf(p).ok())
            .unwrap_or_else(|| workdir.to_owned());
        let digest = Sha256::digest(canon.as_str().as_bytes());
        let mut hex = String::with_capacity(16);
        for b in &digest[..8] {
            let _ = write!(hex, "{b:02x}");
        }
        self.root_dir.join(hex)
    }
}

fn sanitized_git_command() -> Command {
    let mut cmd = Command::new("git");
    cmd.env_clear();
    for var in SAFE_ENV_WHITELIST {
        if let Ok(val) = std::env::var(var) {
            cmd.env(var, val);
        }
    }
    cmd
}

fn ensure_shadow_repo(repo_dir: &Utf8Path) -> Result<(), JournalError> {
    if repo_dir.join("HEAD").exists() {
        return Ok(());
    }
    if let Some(parent) = repo_dir.parent() {
        std::fs::create_dir_all(parent.as_std_path()).map_err(JournalError::Io)?;
    }
    paths::ensure_private_dir(repo_dir).map_err(JournalError::Io)?;
    let out = sanitized_git_command()
        .args(["init", "--bare", "--quiet"])
        .arg(repo_dir.as_std_path())
        .output()
        .map_err(JournalError::Io)?;
    if !out.status.success() {
        return Err(JournalError::Io(std::io::Error::other(format!(
            "shadow git init failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ))));
    }
    Ok(())
}

/// 读取用户仓库当前分支名（仅只读查询；非 git 仓库返回 `None`）。
fn detect_user_branch(workdir: &Utf8Path) -> Option<String> {
    if !workdir.join(".git").exists() {
        return None;
    }
    let out = sanitized_git_command()
        .arg("-C")
        .arg(workdir.as_std_path())
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!name.is_empty()).then_some(name)
}

/// 捕获工作区当前状态到 Shadow Git 仓库并返回 `tree_sha`（不写入任何 ref/commit，不污染用户 `.git`）。
fn capture_tree_sha(repo_dir: &Utf8Path, workdir: &Utf8Path) -> Result<String, JournalError> {
    ensure_shadow_repo(repo_dir)?;
    let index_file = repo_dir.join(format!("index.{}", ulid::Ulid::new()));
    let cleanup = IndexCleanup(index_file.clone());

    let mut add_cmd = sanitized_git_command();
    add_cmd
        .env("GIT_DIR", repo_dir.as_std_path())
        .env("GIT_WORK_TREE", workdir.as_std_path())
        .env("GIT_INDEX_FILE", index_file.as_std_path())
        .args(["add", "-A", "--", "."]);
    for pat in SHADOW_EXCLUDES {
        add_cmd.arg(pat);
    }
    let add_out = add_cmd.output().map_err(JournalError::Io)?;
    if !add_out.status.success() {
        return Err(JournalError::Io(std::io::Error::other(format!(
            "shadow git add failed: {}",
            String::from_utf8_lossy(&add_out.stderr)
        ))));
    }

    let tree_out = sanitized_git_command()
        .env("GIT_DIR", repo_dir.as_std_path())
        .env("GIT_WORK_TREE", workdir.as_std_path())
        .env("GIT_INDEX_FILE", index_file.as_std_path())
        .arg("write-tree")
        .output()
        .map_err(JournalError::Io)?;
    drop(cleanup);
    if !tree_out.status.success() {
        return Err(JournalError::Io(std::io::Error::other(format!(
            "shadow git write-tree failed: {}",
            String::from_utf8_lossy(&tree_out.stderr)
        ))));
    }
    let sha = String::from_utf8_lossy(&tree_out.stdout).trim().to_string();
    if sha.len() < 7 {
        return Err(JournalError::Io(std::io::Error::other(
            "shadow git returned invalid tree sha",
        )));
    }
    Ok(sha)
}

/// 将指定 `tree_sha` 恢复到 `workdir`，仅覆盖被追踪工作区文件，严禁触碰 `.git`。
fn restore_tree_sha(
    repo_dir: &Utf8Path,
    workdir: &Utf8Path,
    tree_sha: &str,
) -> Result<(), JournalError> {
    validate_workdir_no_symlink_escape(workdir.as_std_path())?;
    let index_file = repo_dir.join(format!("restore.{}", ulid::Ulid::new()));
    let cleanup = IndexCleanup(index_file.clone());

    let read_out = sanitized_git_command()
        .env("GIT_DIR", repo_dir.as_std_path())
        .env("GIT_WORK_TREE", workdir.as_std_path())
        .env("GIT_INDEX_FILE", index_file.as_std_path())
        .args(["read-tree", tree_sha])
        .output()
        .map_err(JournalError::Io)?;
    if !read_out.status.success() {
        return Err(JournalError::Io(std::io::Error::other(format!(
            "shadow git read-tree failed: {}",
            String::from_utf8_lossy(&read_out.stderr)
        ))));
    }

    let checkout_out = sanitized_git_command()
        .env("GIT_DIR", repo_dir.as_std_path())
        .env("GIT_WORK_TREE", workdir.as_std_path())
        .env("GIT_INDEX_FILE", index_file.as_std_path())
        .args(["checkout-index", "-a", "-f"])
        .output()
        .map_err(JournalError::Io)?;
    drop(cleanup);
    if !checkout_out.status.success() {
        return Err(JournalError::Io(std::io::Error::other(format!(
            "shadow git checkout-index failed: {}",
            String::from_utf8_lossy(&checkout_out.stderr)
        ))));
    }
    Ok(())
}

fn validate_workdir_no_symlink_escape(workdir: &Path) -> Result<(), JournalError> {
    let meta = std::fs::symlink_metadata(workdir).map_err(JournalError::Io)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(JournalError::Conflict(format!(
            "refusing to restore checkpoint into symlink or non-directory workdir: {}",
            workdir.display()
        )));
    }
    Ok(())
}

fn verify_branch_guard(
    expected_branch: Option<&str>,
    workdir: &Utf8Path,
) -> Result<(), JournalError> {
    let current_branch = detect_user_branch(workdir);
    if let (Some(exp), Some(cur)) = (expected_branch, current_branch.as_deref())
        && exp != cur
    {
        return Err(JournalError::Conflict(format!(
            "branch mismatch: checkpoint belongs to branch `{exp}`, but workspace is currently on `{cur}`; switch back to `{exp}` before rewinding"
        )));
    }
    Ok(())
}

struct IndexCleanup(Utf8PathBuf);
impl Drop for IndexCleanup {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.0.as_std_path());
    }
}

impl CheckpointStore for ShadowGitCheckpointStore {
    fn capture(
        &self,
        session_id: &SessionId,
        workdir: &Utf8Path,
        turn_index: u32,
        message_count: usize,
    ) -> BoxFuture<'_, Result<Option<CheckpointRecord>, JournalError>> {
        let repo_dir = self.shadow_repo_dir(workdir);
        let wd = workdir.to_owned();
        let sid = session_id.clone();
        let sessions = Arc::clone(&self.sessions);
        Box::pin(async move {
            let (tree_sha, branch) = tokio::task::spawn_blocking(move || {
                let sha = capture_tree_sha(&repo_dir, &wd)?;
                let branch = detect_user_branch(&wd);
                Ok::<_, JournalError>((sha, branch))
            })
            .await
            .map_err(|e| JournalError::Io(std::io::Error::other(e.to_string())))??;

            let mut guard = sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entry = guard.entry(sid.clone()).or_default();
            if entry
                .history
                .last()
                .is_some_and(|prev| prev.tree_sha == tree_sha)
            {
                return Ok(None);
            }
            let rec = CheckpointRecord {
                id: ulid::Ulid::new().to_string(),
                session_id: sid,
                turn_index,
                branch,
                tree_sha,
                message_count,
                created_at: OffsetDateTime::now_utc(),
            };
            entry.history.push(rec.clone());
            entry.redo_stack.clear();
            if entry.history.len() > MAX_CHECKPOINTS_PER_SESSION {
                let overflow = entry.history.len() - MAX_CHECKPOINTS_PER_SESSION;
                entry.history.drain(0..overflow);
            }
            Ok(Some(rec))
        })
    }

    fn rewind(
        &self,
        session_id: &SessionId,
        workdir: &Utf8Path,
        steps: usize,
        mode: RewindMode,
    ) -> BoxFuture<'_, Result<RewindReport, JournalError>> {
        let repo_dir = self.shadow_repo_dir(workdir);
        let wd = workdir.to_owned();
        let sid = session_id.clone();
        let sessions = Arc::clone(&self.sessions);
        Box::pin(async move {
            let steps = steps.max(1);
            let target = {
                let guard = sessions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(state) = guard.get(&sid) else {
                    return Err(JournalError::NoEntries);
                };
                if state.history.is_empty() {
                    return Err(JournalError::NoEntries);
                }
                let target_idx = state.history.len().saturating_sub(steps);
                state.history[target_idx].clone()
            };

            let redo_snapshot = if matches!(mode, RewindMode::CodeOnly | RewindMode::Both) {
                let repo_clone = repo_dir.clone();
                let wd_clone = wd.clone();
                let target_branch = target.branch.clone();
                let target_sha = target.tree_sha.clone();
                let current_sha = tokio::task::spawn_blocking(move || {
                    verify_branch_guard(target_branch.as_deref(), &wd_clone)?;
                    let pre_sha = capture_tree_sha(&repo_clone, &wd_clone)?;
                    restore_tree_sha(&repo_clone, &wd_clone, &target_sha)?;
                    Ok::<_, JournalError>(pre_sha)
                })
                .await
                .map_err(|e| JournalError::Io(std::io::Error::other(e.to_string())))??;
                Some(CheckpointRecord {
                    id: ulid::Ulid::new().to_string(),
                    session_id: sid.clone(),
                    turn_index: target.turn_index,
                    branch: target.branch.clone(),
                    tree_sha: current_sha,
                    message_count: target.message_count,
                    created_at: OffsetDateTime::now_utc(),
                })
            } else {
                None
            };

            let mut guard = sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let state = guard.entry(sid).or_default();
            if let Some(redo) = redo_snapshot {
                state.redo_stack.push(redo);
            }
            let keep_len = state.history.len().saturating_sub(steps).max(1);
            state.history.truncate(keep_len);

            Ok(RewindReport {
                checkpoint_id: target.id,
                tree_sha: target.tree_sha,
                restored_message_count: target.message_count,
                mode,
                redo_available: !state.redo_stack.is_empty(),
            })
        })
    }

    fn redo_rewind(
        &self,
        session_id: &SessionId,
        workdir: &Utf8Path,
    ) -> BoxFuture<'_, Result<RewindReport, JournalError>> {
        let repo_dir = self.shadow_repo_dir(workdir);
        let wd = workdir.to_owned();
        let sid = session_id.clone();
        let sessions = Arc::clone(&self.sessions);
        Box::pin(async move {
            let redo_target = {
                let mut guard = sessions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(state) = guard.get_mut(&sid) else {
                    return Err(JournalError::NoEntries);
                };
                state.redo_stack.pop().ok_or(JournalError::NoEntries)?
            };

            let repo_clone = repo_dir.clone();
            let wd_clone = wd.clone();
            let branch = redo_target.branch.clone();
            let sha = redo_target.tree_sha.clone();
            tokio::task::spawn_blocking(move || {
                verify_branch_guard(branch.as_deref(), &wd_clone)?;
                restore_tree_sha(&repo_clone, &wd_clone, &sha)
            })
            .await
            .map_err(|e| JournalError::Io(std::io::Error::other(e.to_string())))??;

            let mut guard = sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let state = guard.entry(sid).or_default();
            state.history.push(redo_target.clone());
            Ok(RewindReport {
                checkpoint_id: redo_target.id,
                tree_sha: redo_target.tree_sha,
                restored_message_count: redo_target.message_count,
                mode: RewindMode::CodeOnly,
                redo_available: !state.redo_stack.is_empty(),
            })
        })
    }

    fn list(
        &self,
        session_id: &SessionId,
    ) -> BoxFuture<'_, Result<Vec<CheckpointRecord>, JournalError>> {
        let sid = session_id.clone();
        let sessions = Arc::clone(&self.sessions);
        Box::pin(async move {
            let guard = sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Ok(guard
                .get(&sid)
                .map(|s| s.history.clone())
                .unwrap_or_default())
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;

    #[tokio::test]
    async fn shadow_git_captures_dedups_rewinds_and_redos_without_touching_user_git() {
        let shadow_tmp = tempfile::tempdir().expect("shadow tmp");
        let work_tmp = tempfile::tempdir().expect("work tmp");
        let shadow_root = Utf8PathBuf::from_path_buf(shadow_tmp.path().to_path_buf()).unwrap();
        let workdir = Utf8PathBuf::from_path_buf(work_tmp.path().to_path_buf()).unwrap();

        std::fs::write(workdir.join("main.rs"), "fn main() { println!(\"v1\"); }\n").unwrap();
        let store = ShadowGitCheckpointStore::with_root(shadow_root);
        let sid = "sess_cp_1".to_string();

        let cp1 = store
            .capture(&sid, &workdir, 1, 2)
            .await
            .expect("capture 1")
            .expect("first checkpoint created");
        // Identical tree must deduplicate to None
        assert!(
            store
                .capture(&sid, &workdir, 2, 4)
                .await
                .expect("capture dedup")
                .is_none()
        );

        // Simulate shell.run mutating workspace outside FileChangeJournal
        std::fs::write(workdir.join("main.rs"), "fn main() { println!(\"v2\"); }\n").unwrap();
        let report = store
            .rewind(&sid, &workdir, 1, RewindMode::Both)
            .await
            .expect("rewind ok");
        assert_eq!(report.tree_sha, cp1.tree_sha);
        assert!(report.redo_available);
        assert_eq!(
            std::fs::read_to_string(workdir.join("main.rs")).unwrap(),
            "fn main() { println!(\"v1\"); }\n"
        );
        assert!(!workdir.join(".git").exists(), "must never create .git inside user workdir");

        // Redo restores v2
        let redo = store.redo_rewind(&sid, &workdir).await.expect("redo ok");
        assert!(!redo.redo_available);
        assert_eq!(
            std::fs::read_to_string(workdir.join("main.rs")).unwrap(),
            "fn main() { println!(\"v2\"); }\n"
        );
        let _ = redo.tree_sha;
    }
}
