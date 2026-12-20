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
    CheckpointRecord, CheckpointStore, DiffEntry, FileChange, JournalError, RewindMode,
    RewindReport,
};
use minicoding_core::model::SessionId;
use minicoding_core::paths;
use minicoding_core::provider::BoxFuture;
use minicoding_core::tool::SAFE_ENV_WHITELIST;
use minicoding_core::util::fs_private::write_private;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use time::OffsetDateTime;

/// 单会话保留的最大检查点数（C-07 防无界增长）。
const MAX_CHECKPOINTS_PER_SESSION: usize = 64;
/// 单次 Shadow Git diff 最多展示文件数（C-07 防超大变更撑爆响应）。
const MAX_DIFF_FILES: usize = 64;
/// 单文件 diff blob 读取上限（64 KiB，对齐 Web `/workspace/read` 截断上限）。
const MAX_DIFF_BLOB_BYTES: usize = 64 * 1024;

/// Shadow Git 排除路径规范（永不纳入用户 `.git`、嵌套子代理 worktree 或任意层级的构建/依赖目录）。
///
/// 注：`:!node_modules` 仅排除顶层目录，对 monorepo 内嵌目录（如 `crates/minicoding-web/node_modules`）无效，
/// 必须配合 `:(exclude,glob)**/...` 递归排除，避免每轮检查点扫描数万依赖文件导致秒级首轮延迟。
const SHADOW_EXCLUDES: &[&str] = &[
    ":!.git",
    ":!.hg",
    ":!.svn",
    ":!.minicoding/worktrees",
    ":!target",
    ":!node_modules",
    ":!.venv",
    ":!dist",
    ":(exclude,glob)**/.git",
    ":(exclude,glob)**/target",
    ":(exclude,glob)**/node_modules",
    ":(exclude,glob)**/.venv",
    ":(exclude,glob)**/dist",
    ":(exclude,glob)**/__pycache__",
];

#[derive(Default, Clone, Serialize, Deserialize)]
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

    fn session_index_path(&self, session_id: &str) -> Utf8PathBuf {
        let safe: String = session_id
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let name = if safe.is_empty() {
            "default".to_string()
        } else {
            safe
        };
        self.root_dir.join("sessions").join(format!("{name}.json"))
    }
}

fn load_persisted_state(path: &Utf8Path) -> SessionCheckpointState {
    let Ok(raw) = std::fs::read_to_string(path.as_std_path()) else {
        return SessionCheckpointState::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_persisted_state(path: &Utf8Path, state: &SessionCheckpointState) {
    if let Some(parent) = path.parent() {
        if let Some(grand) = parent.parent()
            && !grand.as_str().is_empty()
            && let Err(e) = std::fs::create_dir_all(grand.as_std_path())
        {
            tracing::warn!(path = %grand, error = %e, "shadow checkpoint root dir create failed");
            return;
        }
        if let Err(e) = paths::ensure_private_dir(parent) {
            tracing::warn!(path = %parent, error = %e, "shadow checkpoint sessions dir create failed");
            return;
        }
    }
    if let Ok(json) = serde_json::to_string_pretty(state)
        && let Err(e) = write_private(path.as_std_path(), json.as_bytes())
    {
        tracing::warn!(path = %path, error = %e, "shadow checkpoint index persist failed");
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
    // 禁用 autocrlf、fsmonitor 与仓库钩子：确保检查点逐字节无损还原，且绝不执行用户/系统 hook。
    cmd.args([
        "-c",
        "core.autocrlf=false",
        "-c",
        "core.safecrlf=false",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.hooksPath=/dev/null",
    ]);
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

/// 列出给定 `tree_sha` 下的全部工作区相对文件路径（`-z` NUL 分隔，兼容含空格/非 ASCII 路径）。
fn list_tree_files(repo_dir: &Utf8Path, tree_sha: &str) -> Result<HashSet<String>, JournalError> {
    let out = sanitized_git_command()
        .env("GIT_DIR", repo_dir.as_std_path())
        .args(["ls-tree", "-r", "-z", "--name-only", tree_sha])
        .output()
        .map_err(JournalError::Io)?;
    if !out.status.success() {
        return Err(JournalError::Io(std::io::Error::other(format!(
            "shadow git ls-tree failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ))));
    }
    let files = out
        .stdout
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .filter_map(|s| std::str::from_utf8(s).ok().map(str::to_string))
        .collect();
    Ok(files)
}

/// 安全移除检查点之后新增的孤儿文件（绝不触碰 `.git`、符号链接或越界路径），并清理空父目录。
fn remove_orphan_files(
    workdir: &Utf8Path,
    current_files: &HashSet<String>,
    target_files: &HashSet<String>,
) -> Result<(), JournalError> {
    let workdir_std = workdir.as_std_path();
    for rel in current_files {
        if target_files.contains(rel) {
            continue;
        }
        let rel_path = Path::new(rel);
        if rel_path.is_absolute()
            || rel_path.components().any(|c| {
                matches!(c, std::path::Component::ParentDir)
                    || matches!(c, std::path::Component::Normal(s) if matches!(s.to_str(), Some(".git" | ".hg" | ".svn")))
            })
        {
            continue;
        }
        let full = workdir_std.join(rel_path);
        let Ok(meta) = std::fs::symlink_metadata(&full) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        std::fs::remove_file(&full).map_err(JournalError::Io)?;
        // 清理变为全空的中间子目录（停在 workdir 边界内）
        let mut parent = full.parent();
        while let Some(dir) = parent {
            if dir == workdir_std || !dir.starts_with(workdir_std) {
                break;
            }
            if std::fs::remove_dir(dir).is_err() {
                break;
            }
            parent = dir.parent();
        }
    }
    Ok(())
}

/// 将指定 `tree_sha` 恢复到 `workdir`，还原旧文件并精准清理该检查点之后新增的文件，严禁触碰 `.git`。
fn restore_tree_sha(
    repo_dir: &Utf8Path,
    workdir: &Utf8Path,
    tree_sha: &str,
    current_tree_sha: Option<&str>,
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

    if let Some(cur_sha) = current_tree_sha {
        let current_files = list_tree_files(repo_dir, cur_sha)?;
        let target_files = list_tree_files(repo_dir, tree_sha)?;
        remove_orphan_files(workdir, &current_files, &target_files)?;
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
        let index_path = self.session_index_path(session_id);
        let wd = workdir.to_owned();
        let sid = session_id.clone();
        let sessions = Arc::clone(&self.sessions);
        Box::pin(async move {
            let repo_for_capture = repo_dir.clone();
            let (tree_sha, branch) = tokio::task::spawn_blocking(move || {
                let sha = capture_tree_sha(&repo_for_capture, &wd)?;
                let branch = detect_user_branch(&wd);
                Ok::<_, JournalError>((sha, branch))
            })
            .await
            .map_err(|e| JournalError::Io(std::io::Error::other(e.to_string())))??;

            let maybe_save = {
                let mut guard = sessions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let entry = guard
                    .entry(sid.clone())
                    .or_insert_with(|| load_persisted_state(&index_path));
                if entry
                    .history
                    .last()
                    .is_some_and(|prev| prev.tree_sha == tree_sha)
                {
                    None
                } else {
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
                    let pruned = if entry.history.len() > MAX_CHECKPOINTS_PER_SESSION {
                        let overflow = entry.history.len() - MAX_CHECKPOINTS_PER_SESSION;
                        entry.history.drain(0..overflow);
                        true
                    } else {
                        false
                    };
                    Some((rec, entry.clone(), pruned))
                }
            };
            let Some((rec, snapshot_to_save, pruned)) = maybe_save else {
                return Ok(None);
            };
            let _ = tokio::task::spawn_blocking(move || {
                save_persisted_state(&index_path, &snapshot_to_save);
                if pruned {
                    let _ = sanitized_git_command()
                        .env("GIT_DIR", repo_dir.as_std_path())
                        .args(["gc", "--auto", "--quiet"])
                        .output();
                }
            })
            .await;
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
        let index_path = self.session_index_path(session_id);
        let wd = workdir.to_owned();
        let sid = session_id.clone();
        let sessions = Arc::clone(&self.sessions);
        Box::pin(async move {
            let steps = steps.max(1);
            let target = {
                let mut guard = sessions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let state = guard
                    .entry(sid.clone())
                    .or_insert_with(|| load_persisted_state(&index_path));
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
                    restore_tree_sha(&repo_clone, &wd_clone, &target_sha, Some(&pre_sha))?;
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

            let (redo_available, snapshot_to_save) = {
                let mut guard = sessions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let state = guard.entry(sid).or_default();
                if let Some(redo) = redo_snapshot {
                    state.redo_stack.push(redo);
                }
                let keep_len = state.history.len().saturating_sub(steps).max(1);
                state.history.truncate(keep_len);
                (!state.redo_stack.is_empty(), state.clone())
            };
            let _ = tokio::task::spawn_blocking(move || {
                save_persisted_state(&index_path, &snapshot_to_save);
            })
            .await;

            Ok(RewindReport {
                checkpoint_id: target.id,
                tree_sha: target.tree_sha,
                restored_message_count: target.message_count,
                mode,
                redo_available,
            })
        })
    }

    fn redo_rewind(
        &self,
        session_id: &SessionId,
        workdir: &Utf8Path,
    ) -> BoxFuture<'_, Result<RewindReport, JournalError>> {
        let repo_dir = self.shadow_repo_dir(workdir);
        let index_path = self.session_index_path(session_id);
        let wd = workdir.to_owned();
        let sid = session_id.clone();
        let sessions = Arc::clone(&self.sessions);
        Box::pin(async move {
            // 先 peek 而非 pop：若分支守卫或恢复失败，不丢失 redo 栈条目。
            let redo_target = {
                let mut guard = sessions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let state = guard
                    .entry(sid.clone())
                    .or_insert_with(|| load_persisted_state(&index_path));
                state
                    .redo_stack
                    .last()
                    .cloned()
                    .ok_or(JournalError::NoEntries)?
            };

            let repo_clone = repo_dir.clone();
            let wd_clone = wd.clone();
            let branch = redo_target.branch.clone();
            let sha = redo_target.tree_sha.clone();
            tokio::task::spawn_blocking(move || {
                verify_branch_guard(branch.as_deref(), &wd_clone)?;
                let pre_sha = capture_tree_sha(&repo_clone, &wd_clone)?;
                restore_tree_sha(&repo_clone, &wd_clone, &sha, Some(&pre_sha))
            })
            .await
            .map_err(|e| JournalError::Io(std::io::Error::other(e.to_string())))??;

            let (redo_available, snapshot_to_save) = {
                let mut guard = sessions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let state = guard.entry(sid).or_default();
                let popped = state
                    .redo_stack
                    .pop()
                    .unwrap_or_else(|| redo_target.clone());
                state.history.push(popped);
                (!state.redo_stack.is_empty(), state.clone())
            };
            let _ = tokio::task::spawn_blocking(move || {
                save_persisted_state(&index_path, &snapshot_to_save);
            })
            .await;
            Ok(RewindReport {
                checkpoint_id: redo_target.id,
                tree_sha: redo_target.tree_sha,
                restored_message_count: redo_target.message_count,
                mode: RewindMode::CodeOnly,
                redo_available,
            })
        })
    }

    fn list(
        &self,
        session_id: &SessionId,
    ) -> BoxFuture<'_, Result<Vec<CheckpointRecord>, JournalError>> {
        let sid = session_id.clone();
        let index_path = self.session_index_path(session_id);
        let sessions = Arc::clone(&self.sessions);
        Box::pin(async move {
            let mut guard = sessions
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let state = guard
                .entry(sid)
                .or_insert_with(|| load_persisted_state(&index_path));
            Ok(state.history.clone())
        })
    }

    fn diff_session(
        &self,
        session_id: &SessionId,
        workdir: &Utf8Path,
    ) -> BoxFuture<'_, Result<Vec<DiffEntry>, JournalError>> {
        let repo_dir = self.shadow_repo_dir(workdir);
        let index_path = self.session_index_path(session_id);
        let wd = workdir.to_owned();
        let sid = session_id.clone();
        let sessions = Arc::clone(&self.sessions);
        Box::pin(async move {
            let base_info = {
                let mut guard = sessions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let state = guard
                    .entry(sid)
                    .or_insert_with(|| load_persisted_state(&index_path));
                state
                    .history
                    .first()
                    .map(|first| (first.tree_sha.clone(), state.history.len()))
            };
            let Some((base_sha, cp_count)) = base_info else {
                return Ok(Vec::new());
            };
            tokio::task::spawn_blocking(move || {
                compute_shadow_diff(&repo_dir, &wd, &base_sha, cp_count)
            })
            .await
            .map_err(|e| JournalError::Io(std::io::Error::other(e.to_string())))?
        })
    }
}

/// 读取 Shadow Git 对象内容（受 [`MAX_DIFF_BLOB_BYTES`] 限制，敏感路径按 C-04 脱敏）。
fn read_shadow_blob(repo_dir: &Utf8Path, spec: &str, rel_path: &Utf8Path) -> Vec<u8> {
    let Ok(out) = sanitized_git_command()
        .env("GIT_DIR", repo_dir.as_std_path())
        .args(["cat-file", "-p", spec])
        .output()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let slice = &out.stdout[..out.stdout.len().min(MAX_DIFF_BLOB_BYTES)];
    if minicoding_core::policy::is_sensitive_path(rel_path) {
        let text = String::from_utf8_lossy(slice);
        return minicoding_core::policy::redact(&text).into_bytes();
    }
    slice.to_vec()
}

/// 通过 Shadow Git `diff-tree` 对比会话初始检查点与当前工作区，产出跨重启持久化 `DiffEntry`。
fn compute_shadow_diff(
    repo_dir: &Utf8Path,
    workdir: &Utf8Path,
    base_sha: &str,
    cp_count: usize,
) -> Result<Vec<DiffEntry>, JournalError> {
    if !repo_dir.join("HEAD").exists() {
        return Ok(Vec::new());
    }
    let head_sha = capture_tree_sha(repo_dir, workdir)?;
    if head_sha == base_sha {
        return Ok(Vec::new());
    }
    let out = sanitized_git_command()
        .env("GIT_DIR", repo_dir.as_std_path())
        .args([
            "diff-tree",
            "-r",
            "--raw",
            "-z",
            "--no-renames",
            base_sha,
            &head_sha,
        ])
        .output()
        .map_err(JournalError::Io)?;
    if !out.status.success() {
        return Err(JournalError::Io(std::io::Error::other(format!(
            "shadow git diff-tree failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ))));
    }

    // `-z` 原始格式为成对 NUL 分隔项：`<meta status>\0<path>\0`
    let mut parts = out.stdout.split(|&b| b == 0).filter(|s| !s.is_empty());
    let mut files = Vec::new();
    while let (Some(meta_bytes), Some(path_bytes)) = (parts.next(), parts.next()) {
        if files.len() >= MAX_DIFF_FILES {
            break;
        }
        let meta_str = String::from_utf8_lossy(meta_bytes);
        let status = meta_str
            .split_whitespace()
            .last()
            .and_then(|s| s.chars().next())
            .unwrap_or('M');
        let Ok(rel_str) = std::str::from_utf8(path_bytes) else {
            continue;
        };
        let rel_path = Utf8PathBuf::from(rel_str);
        let change = match status {
            'A' => {
                let after = read_shadow_blob(repo_dir, &format!("{head_sha}:{rel_str}"), &rel_path);
                FileChange::Created {
                    path: rel_path,
                    content: after,
                }
            }
            'D' => {
                let before =
                    read_shadow_blob(repo_dir, &format!("{base_sha}:{rel_str}"), &rel_path);
                FileChange::Deleted {
                    path: rel_path,
                    content: before,
                }
            }
            _ => {
                let before =
                    read_shadow_blob(repo_dir, &format!("{base_sha}:{rel_str}"), &rel_path);
                let after = read_shadow_blob(repo_dir, &format!("{head_sha}:{rel_str}"), &rel_path);
                FileChange::Edited {
                    path: rel_path,
                    before,
                    after,
                }
            }
        };
        files.push(change);
    }

    if files.is_empty() {
        return Ok(Vec::new());
    }
    let short_base = &base_sha[..base_sha.len().min(7)];
    let short_head = &head_sha[..head_sha.len().min(7)];
    Ok(vec![DiffEntry {
        op_id: format!("checkpoint:{short_base}..{short_head}"),
        prompt_snippet: format!("Shadow Git workspace diff ({cp_count} checkpoint(s))"),
        files,
    }])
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
        let store = ShadowGitCheckpointStore::with_root(shadow_root.clone());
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

        // Simulate shell.run mutating existing file AND creating a brand new file outside FileChangeJournal
        std::fs::write(workdir.join("main.rs"), "fn main() { println!(\"v2\"); }\n").unwrap();
        std::fs::create_dir_all(workdir.join("generated")).unwrap();
        std::fs::write(workdir.join("generated/orphan.rs"), "// newly created\n").unwrap();

        // Reload a brand-new store instance from disk to verify cross-restart persistence (--resume)
        let reopened = ShadowGitCheckpointStore::with_root(shadow_root.clone());
        let listed = reopened.list(&sid).await.expect("list after reopen");
        assert_eq!(listed.len(), 1);

        let report = reopened
            .rewind(&sid, &workdir, 1, RewindMode::Both)
            .await
            .expect("rewind ok");
        assert_eq!(report.tree_sha, cp1.tree_sha);
        assert!(report.redo_available);
        assert_eq!(
            std::fs::read_to_string(workdir.join("main.rs")).unwrap(),
            "fn main() { println!(\"v1\"); }\n"
        );
        assert!(
            !workdir.join("generated/orphan.rs").exists(),
            "files created after checkpoint must be removed on rewind"
        );
        assert!(
            !workdir.join(".git").exists(),
            "must never create .git inside user workdir"
        );

        // Redo restores v2 and the newly created file
        let redo = reopened.redo_rewind(&sid, &workdir).await.expect("redo ok");
        assert!(!redo.redo_available);
        assert_eq!(
            std::fs::read_to_string(workdir.join("main.rs")).unwrap(),
            "fn main() { println!(\"v2\"); }\n"
        );
        assert!(workdir.join("generated/orphan.rs").exists());
        let _ = redo.tree_sha;
    }

    #[tokio::test]
    async fn shadow_git_diff_session_reports_edits_creates_and_redacts_secrets() {
        let shadow_tmp = tempfile::tempdir().expect("shadow tmp");
        let work_tmp = tempfile::tempdir().expect("work tmp");
        let shadow_root = Utf8PathBuf::from_path_buf(shadow_tmp.path().to_path_buf()).unwrap();
        let workdir = Utf8PathBuf::from_path_buf(work_tmp.path().to_path_buf()).unwrap();

        std::fs::write(workdir.join("lib.rs"), "pub fn v() -> u32 { 1 }\n").unwrap();
        let store = ShadowGitCheckpointStore::with_root(shadow_root.clone());
        let sid = "sess_diff_1".to_string();
        store
            .capture(&sid, &workdir, 1, 1)
            .await
            .expect("capture")
            .expect("initial checkpoint");

        // 无变更时 diff 为空
        assert!(store.diff_session(&sid, &workdir).await.unwrap().is_empty());

        // 模拟 shell.run 修改源码并创建含密钥的 .env
        std::fs::write(workdir.join("lib.rs"), "pub fn v() -> u32 { 2 }\n").unwrap();
        std::fs::write(
            workdir.join(".env"),
            "OPENAI_API_KEY=sk-secret-value-9876543210\n",
        )
        .unwrap();

        // 跨重启重开后仍可读出完整工作区差异，且 .env 经 C-04 脱敏
        let reopened = ShadowGitCheckpointStore::with_root(shadow_root);
        let diffs = reopened
            .diff_session(&sid, &workdir)
            .await
            .expect("diff ok");
        assert_eq!(diffs.len(), 1);
        assert!(diffs[0].op_id.starts_with("checkpoint:"));
        assert_eq!(diffs[0].files.len(), 2);

        let env_change = diffs[0]
            .files
            .iter()
            .find(|f| f.path().as_str() == ".env")
            .expect(".env change present");
        let env_text = String::from_utf8_lossy(env_change.after_content());
        assert!(
            !env_text.contains("sk-secret-value-9876543210"),
            "sensitive diff blob must be redacted: {env_text}"
        );
    }
}
