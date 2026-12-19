//! ：worktree 隔离子 Agent runner（`design.md` §7.5）。
//!
//! `WorktreeSubagentRunner` 是装饰器：包裹一个内部 runner（如未来的
//! `InProcessSubagentRunner`），在派发前后处理 git worktree 生命周期。
//!
//! ## 流程
//!
//! 1. `git worktree add -b {branch} {worktree_path}` 创建隔离工作目录
//! 2. 委托内部 runner 执行子 Agent（worktree 路径经 `spec.workdir` 传入，
//!    见下方"内层 runner 契约"）
//! 3. 按 `merge_back` 策略合并改动回主 worktree
//! 4. `auto_cleanup` 时删除 worktree + 分支
//!
//! ## 内层 runner 契约
//!
//! 本装饰器创建 worktree 成功后，**必须**把 worktree 绝对路径写入
//! `spec.workdir` 再委托内层 runner；内层 runner 构造子 Runtime 时以该字段为
//! 工作目录（`ToolContext::workdir`）。当前 sdk/cli 尚无真实内层 runner 实现
//! （默认注入 `NoopSubagentRunner`），未来实现时若忽略 `spec.workdir`，
//! 子 Agent 将在父进程 CWD 工作，worktree 隔离空转——接线点见
//! `SubagentSpec.workdir` 字段文档。
//!
//! ## 降级
//!
//! 非 git 仓库时降级为 `Shared` 隔离（记 warn），继续委托内部 runner。

use minicoding_core::agent::SubagentRunner;
use minicoding_core::model::{
    Isolation, MergeStrategy, RuntimeError, SubagentResult, SubagentSpec,
};
use minicoding_core::provider::BoxFuture;
use std::sync::Arc;

/// 构造环境白名单化的 git 子进程命令。
///
/// 此前本模块的 git 子进程继承完整进程环境——git 在 cherry-pick/merge/worktree
/// add 时会执行仓库侧 hook（core.hooksPath），完整环境含 `OPENAI_API_KEY` 等
/// 凭证，恶意仓库钩子可窃取（C-04 旁路）。统一 `env_clear` + `SAFE_ENV_WHITELIST`
/// 白名单，与 `git/diff.rs`、`shell/run.rs` 同款防线。
fn git_cmd(workdir: &camino::Utf8PathBuf) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("git");
    cmd.current_dir(workdir.as_std_path());
    // 禁用仓库外部 hooks 与 fsmonitor，防止恶意仓库在 worktree/cherry-pick/merge 期间触发任意代码执行。
    cmd.args([
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.hooksPath=/dev/null",
    ]);
    cmd.env_clear();
    cmd.envs(minicoding_core::tool::sanitized_env());
    cmd
}

/// Worktree 初始化钩子脚本最大字节上限（32 KiB，C-07 防异常脚本）。
const MAX_SETUP_HOOK_BYTES: u64 = 32 * 1024;
/// Worktree 初始化钩子执行超时（30s）。
const SETUP_HOOK_TIMEOUT_SECS: u64 = 30;

/// Worktree 隔离子 Agent runner（装饰器）。
///
/// 包裹内部 runner，在 `spawn` 前后处理 git worktree 创建/初始化钩子/合并/清理。
/// 非 git 仓库时降级为 `Shared`（不创建 worktree，直接委托）。
#[allow(clippy::module_name_repetitions)] // 命名与 NoopSubagentRunner/SubagentRunner 家族保持一致
pub struct WorktreeSubagentRunner {
    /// 内部 runner（实际执行 Agent 循环）。
    inner: Arc<dyn SubagentRunner>,
    /// 主工作目录（git 仓库根）。
    workdir: camino::Utf8PathBuf,
    /// 是否允许执行 `.minicoding/worktree-setup.{sh,ps1}` 仓库初始化钩子（默认关闭，需显式开启）。
    allow_setup_hook: bool,
}

impl WorktreeSubagentRunner {
    /// 创建 worktree runner（默认关闭仓库 setup hook，遵守 fail-closed 安全基线）。
    ///
    /// `inner`：实际执行 Agent 循环的 runner（如 `InProcessSubagentRunner`）。
    /// `workdir`：主工作目录（git 仓库根），worktree 将创建在 `{workdir}/.minicoding/worktrees/`。
    #[must_use]
    pub fn new(inner: Arc<dyn SubagentRunner>, workdir: camino::Utf8PathBuf) -> Self {
        Self {
            inner,
            workdir,
            allow_setup_hook: false,
        }
    }

    /// 显式开启或关闭 `.minicoding/worktree-setup` 初始化钩子（RFC-0004 Track 3）。
    #[must_use]
    pub const fn with_setup_hook(mut self, allow: bool) -> Self {
        self.allow_setup_hook = allow;
        self
    }

    /// 若已启用 `allow_setup_hook` 且存在受控初始化脚本，经 Shell AST 黑名单校验后以
    /// `SAFE_ENV_WHITELIST` 与 30s 超时执行（如软链依赖缓存、复制 `.env.example`）。
    async fn run_setup_hook(&self, worktree_path: &camino::Utf8Path) -> Result<(), String> {
        if !self.allow_setup_hook {
            return Ok(());
        }
        let script_path = if cfg!(windows) {
            let cmd_script = self.workdir.join(".minicoding").join("worktree-setup.cmd");
            if cmd_script.exists() {
                cmd_script
            } else {
                self.workdir.join(".minicoding").join("worktree-setup.ps1")
            }
        } else {
            self.workdir.join(".minicoding").join("worktree-setup.sh")
        };
        let Ok(meta) = tokio::fs::symlink_metadata(script_path.as_std_path()).await else {
            return Ok(());
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(format!(
                "refusing symlink or non-file worktree setup hook: {script_path}"
            ));
        }
        if meta.len() > MAX_SETUP_HOOK_BYTES {
            return Err(format!(
                "worktree setup hook exceeds {MAX_SETUP_HOOK_BYTES} bytes limit"
            ));
        }
        let content = tokio::fs::read_to_string(script_path.as_std_path())
            .await
            .map_err(|e| format!("failed to read worktree setup hook: {e}"))?;
        if minicoding_core::policy::is_shell_command_blacklisted(&content) {
            return Err(
                "worktree setup hook blocked by L0 Shell AST security blacklist".to_string(),
            );
        }

        let mut cmd = if cfg!(windows) {
            if script_path.extension() == Some("cmd") {
                let mut c = tokio::process::Command::new("cmd");
                c.args(["/C", script_path.as_str()]);
                c
            } else {
                let mut c = tokio::process::Command::new("powershell");
                c.args([
                    "-NoLogo",
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                    script_path.as_str(),
                ]);
                c
            }
        } else {
            let mut c = tokio::process::Command::new("sh");
            c.arg(script_path.as_str());
            c
        };
        cmd.current_dir(worktree_path.as_std_path())
            .env_clear()
            .envs(minicoding_core::tool::sanitized_env())
            .env("MINICODING_MAIN_WORKDIR", self.workdir.as_str())
            .env("MINICODING_WORKTREE_DIR", worktree_path.as_str())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);

        match tokio::time::timeout(
            std::time::Duration::from_secs(SETUP_HOOK_TIMEOUT_SECS),
            cmd.output(),
        )
        .await
        {
            Ok(Ok(out)) if out.status.success() => {
                tracing::info!(script = %script_path, worktree = %worktree_path, "worktree setup hook succeeded");
                Ok(())
            }
            Ok(Ok(out)) => Err(format!(
                "worktree setup hook exited with {:?}: {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).trim()
            )),
            Ok(Err(e)) => Err(format!("worktree setup hook spawn error: {e}")),
            Err(_) => Err(format!(
                "worktree setup hook timed out after {SETUP_HOOK_TIMEOUT_SECS}s"
            )),
        }
    }

    /// 检查 `workdir` 是否是 git 仓库。
    async fn is_git_repo(&self) -> bool {
        let output = git_cmd(&self.workdir)
            .arg("rev-parse")
            .arg("--is-inside-work-tree")
            .current_dir(&self.workdir)
            .output()
            .await;
        matches!(output, Ok(o) if o.status.success())
    }

    /// 创建 git worktree。
    async fn create_worktree(
        &self,
        branch: &str,
        worktree_path: &camino::Utf8PathBuf,
    ) -> Result<(), RuntimeError> {
        // 确保父目录存在
        if let Some(parent) = worktree_path.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|e| {
                RuntimeError::Io(std::io::Error::other(format!(
                    "创建 worktree 父目录失败: {e}"
                )))
            })?;
        }

        let output = git_cmd(&self.workdir)
            .arg("worktree")
            .arg("add")
            .arg("-b")
            .arg(branch)
            .arg(worktree_path.as_str())
            .current_dir(&self.workdir)
            .output()
            .await?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(RuntimeError::Config(format!(
                "git worktree add 失败: {stderr}"
            )));
        }
        Ok(())
    }

    /// 删除 git worktree 与分支。
    ///
    /// `keep_branch = true`（合并失败）时跳过
    /// `git branch -D`——分支保留供人工恢复未合并的改动副本。
    async fn cleanup_worktree(
        &self,
        worktree_path: &camino::Utf8PathBuf,
        branch: &str,
        keep_branch: bool,
    ) {
        // 删除 worktree
        let _ = git_cmd(&self.workdir)
            .arg("worktree")
            .arg("remove")
            .arg("--force")
            .arg(worktree_path.as_str())
            .current_dir(&self.workdir)
            .output()
            .await;

        if keep_branch {
            tracing::warn!(
                branch = %branch,
                "merge 失败：保留分支（含未合并提交），跳过 branch -D"
            );
            return;
        }

        // 删除分支
        let _ = git_cmd(&self.workdir)
            .arg("branch")
            .arg("-D")
            .arg(branch)
            .current_dir(&self.workdir)
            .output()
            .await;
    }

    /// 按 `merge_back` 策略合并改动回主 worktree。
    async fn merge_back(&self, branch: &str, strategy: MergeStrategy) -> Result<(), RuntimeError> {
        match strategy {
            MergeStrategy::None => Ok(()),
            MergeStrategy::CherryPick => {
                // Apply the full commit range `HEAD..<branch>` so multi-commit subagent work is preserved.
                let range = format!("HEAD..{branch}");
                let output = git_cmd(&self.workdir)
                    .arg("cherry-pick")
                    .arg(&range)
                    .current_dir(&self.workdir)
                    .output()
                    .await?;
                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    let _ = git_cmd(&self.workdir)
                        .arg("cherry-pick")
                        .arg("--abort")
                        .current_dir(&self.workdir)
                        .output()
                        .await;
                    return Err(RuntimeError::Config(format!(
                        "cherry-pick 失败（已 abort）: {stderr}"
                    )));
                }
                Ok(())
            }
            MergeStrategy::MergeCommit => {
                let output = git_cmd(&self.workdir)
                    .arg("merge")
                    .arg("--no-ff")
                    .arg(branch)
                    .arg("-m")
                    .arg(format!("merge subagent branch {branch}"))
                    .current_dir(&self.workdir)
                    .output()
                    .await?;
                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    let _ = git_cmd(&self.workdir)
                        .arg("merge")
                        .arg("--abort")
                        .current_dir(&self.workdir)
                        .output()
                        .await;
                    return Err(RuntimeError::Config(format!(
                        "merge 失败（已 abort）: {stderr}"
                    )));
                }
                Ok(())
            }
        }
    }
}

impl SubagentRunner for WorktreeSubagentRunner {
    fn spawn(
        &self,
        mut spec: SubagentSpec,
        input: String,
    ) -> BoxFuture<'_, Result<SubagentResult, RuntimeError>> {
        Box::pin(async move {
            // 仅 Worktree 隔离走 worktree 流程，Shared 直接委托。
            // 先 clone 隔离规格，避免在 match 内同时持有 spec 的不可变借用与可变写入。
            let worktree_info = match spec.isolation.clone() {
                Isolation::Shared => None,
                Isolation::Worktree(wt_spec) => {
                    if self.is_git_repo().await {
                        // 生成分支名（ULID 编码时间戳 + 随机后缀，避免冲突）
                        let branch = format!("{}{}", wt_spec.branch_prefix, ulid::Ulid::new());
                        let worktree_path = self
                            .workdir
                            .join(".minicoding")
                            .join("worktrees")
                            .join(&branch);

                        match self.create_worktree(&branch, &worktree_path).await {
                            Ok(()) => {
                                tracing::info!(
                                    branch = %branch,
                                    worktree = %worktree_path,
                                    "worktree 已创建"
                                );
                                if let Err(hook_err) = self.run_setup_hook(&worktree_path).await {
                                    tracing::warn!(
                                        worktree = %worktree_path,
                                        error = %hook_err,
                                        "worktree setup hook skipped or failed (continuing)"
                                    );
                                }
                                // Pass the created worktree path to the inner subagent runner.
                                spec.workdir = Some(worktree_path.clone());
                                Some((worktree_path, branch, wt_spec))
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, "创建 worktree 失败，降级为 Shared");
                                spec.isolation = Isolation::Shared;
                                None
                            }
                        }
                    } else {
                        tracing::warn!("workdir 不是 git 仓库，worktree 隔离降级为 Shared");
                        spec.isolation = Isolation::Shared;
                        None
                    }
                }
            };

            // 委托内部 runner 执行
            let mut result = self.inner.spawn(spec, input).await;

            // 处理 worktree 合并与清理
            if let Some((worktree_path, branch, wt_spec)) = worktree_info {
                let merge_result = self.merge_back(&branch, wt_spec.merge_back).await;
                let merge_error = merge_result.as_ref().err().map(ToString::to_string);

                // Preserve the branch when merge fails so unmerged commits remain recoverable.
                let keep_branch = merge_error.is_some();
                if wt_spec.auto_cleanup {
                    self.cleanup_worktree(&worktree_path, &branch, keep_branch)
                        .await;
                    tracing::info!(
                        branch = %branch,
                        branch_kept = keep_branch,
                        "worktree 已清理"
                    );
                }

                if let Some(e) = merge_error {
                    tracing::warn!(error = %e, branch = %branch, "合并 worktree 改动失败");
                    // 合并失败必须让父 Agent 可感知——summary 前缀标注失败事实。
                    if let Ok(r) = result.as_mut() {
                        r.summary = format!(
                            "[警告] worktree 分支 {branch} 的改动合并回主分支失败（{e}），\
                             分支已保留供人工恢复；以下结论基于 worktree 内的执行状态。\n{}",
                            r.summary
                        );
                    }
                }
            }

            result
        })
    }
}

#[cfg(test)]
mod tests {
    //! `WorktreeSubagentRunner` 降级与隔离类型默认值测试。

    use super::*;
    use minicoding_core::agent::SubagentRunner;
    use minicoding_core::model::{SubagentResult, SubagentType, WorktreeSpec};
    use std::sync::Mutex;

    #[test]
    fn isolation_default_is_shared() {
        assert_eq!(Isolation::default(), Isolation::Shared);
    }

    #[test]
    fn worktree_spec_default() {
        let spec = WorktreeSpec::new();
        assert_eq!(spec.branch_prefix, "subagent/");
        assert!(spec.auto_cleanup);
        assert_eq!(spec.merge_back, MergeStrategy::None);
    }

    #[test]
    fn new_runner_holds_workdir_and_inner() {
        // 验证 `new()` 构造的 runner 字段可被后续 `spawn` 正确使用（通过行为验证）。
        let tmp = tempfile::tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
        let inner: Arc<dyn SubagentRunner> = Arc::new(OkRunner::default());
        let runner = WorktreeSubagentRunner::new(inner, workdir.clone());
        // 验证 workdir 持有：非 git 目录 + Shared 隔离应直接委托 OkRunner 成功。
        let spec = SubagentSpec::default_for(SubagentType::GeneralPurpose);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(runner.spawn(spec, "test".to_string()));
        assert!(result.is_ok(), "Shared 隔离应直接委托成功: {result:?}");
    }

    #[tokio::test]
    async fn worktree_runner_degrades_for_non_git_dir() {
        // 非 git 目录中，worktree runner 应降级为 Shared 后委托内部 runner。
        let tmp = tempfile::tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
        let inner: Arc<dyn SubagentRunner> =
            Arc::new(minicoding_core::agent::NoopSubagentRunner::new());
        let runner = WorktreeSubagentRunner::new(inner, workdir);
        let mut spec = SubagentSpec::default_for(SubagentType::GeneralPurpose);
        spec.isolation = Isolation::Worktree(WorktreeSpec::new());
        // NoopSubagentRunner 返回 Config 错误，但 worktree runner 应先降级再委托。
        let result = runner.spawn(spec, "test".to_string()).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn is_git_repo_returns_false_for_plain_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
        let inner: Arc<dyn SubagentRunner> = Arc::new(OkRunner::default());
        let runner = WorktreeSubagentRunner::new(inner, workdir);
        assert!(!runner.is_git_repo().await);
    }

    #[tokio::test]
    async fn is_git_repo_returns_true_after_git_init() {
        let tmp = tempfile::tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
        setup_git_repo(&workdir).await;
        let inner: Arc<dyn SubagentRunner> = Arc::new(OkRunner::default());
        let runner = WorktreeSubagentRunner::new(inner, workdir);
        assert!(runner.is_git_repo().await);
    }

    #[tokio::test]
    async fn spawn_with_shared_isolation_delegates_directly() {
        // Shared 隔离不进入 worktree 流程，直接委托内部 runner。
        let tmp = tempfile::tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
        let inner: Arc<dyn SubagentRunner> = Arc::new(OkRunner::default());
        let runner = WorktreeSubagentRunner::new(inner, workdir);
        let spec = SubagentSpec::default_for(SubagentType::GeneralPurpose);
        // Shared 是默认隔离
        let result = runner.spawn(spec, "hello".to_string()).await;
        assert!(result.is_ok());
        let r = result.unwrap();
        assert!(r.completed);
        assert_eq!(r.summary, "ok");
    }

    #[tokio::test]
    async fn spawn_with_worktree_in_git_repo_full_flow_no_merge() {
        // 完整流程：git 仓库 → 创建 worktree → 委托 → 不合并 → 自动清理。
        let tmp = tempfile::tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
        setup_git_repo(&workdir).await;
        let inner: Arc<dyn SubagentRunner> = Arc::new(OkRunner::default());
        let runner = WorktreeSubagentRunner::new(inner, workdir.clone());

        let mut spec = SubagentSpec::default_for(SubagentType::GeneralPurpose);
        spec.isolation = Isolation::Worktree(WorktreeSpec::new()); // 不合并，自动清理

        let result = runner.spawn(spec, "test".to_string()).await;
        assert!(result.is_ok(), "spawn 应成功: {result:?}");

        // auto_cleanup = true：worktree 应从 `git worktree list` 中移除。
        // 分支名含 `subagent/` 前缀（带斜杠），会在 worktrees/ 下创建嵌套目录，
        // 因此用 `git worktree list` 验证（而非检查目录是否为空）。
        let list = worktree_list(&workdir).await;
        assert!(
            !list.iter().any(|line| line.contains("subagent/")),
            "worktree 应已从 git worktree list 移除: {list:?}"
        );
    }

    #[tokio::test]
    async fn spawn_with_worktree_no_auto_cleanup_keeps_worktree() {
        // auto_cleanup = false：worktree 不应被删除。
        let tmp = tempfile::tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
        setup_git_repo(&workdir).await;
        let inner: Arc<dyn SubagentRunner> = Arc::new(OkRunner::default());
        let runner = WorktreeSubagentRunner::new(inner, workdir.clone());

        let mut spec = SubagentSpec::default_for(SubagentType::GeneralPurpose);
        let mut wt_spec = WorktreeSpec::new();
        wt_spec.auto_cleanup = false;
        spec.isolation = Isolation::Worktree(wt_spec);

        let result = runner.spawn(spec, "test".to_string()).await;
        assert!(result.is_ok(), "spawn 应成功: {result:?}");

        // auto_cleanup = false：worktree 应保留在 `git worktree list` 中。
        let list = worktree_list(&workdir).await;
        assert!(
            list.iter().any(|line| line.contains("subagent/")),
            "worktree 应保留在 git worktree list: {list:?}"
        );
    }

    #[tokio::test]
    async fn spawn_with_worktree_cherrypick_merge_succeeds() {
        // cherry-pick 合并：子 Agent 在 worktree 中提交一个 commit，主分支 cherry-pick。
        let tmp = tempfile::tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
        setup_git_repo(&workdir).await;
        // 内部 runner 在 spec.workdir（worktree 路径）中创建一个文件并提交
        let inner: Arc<dyn SubagentRunner> = Arc::new(CommittingRunner {
            captured: Arc::new(Mutex::new(None)),
        });
        let runner = WorktreeSubagentRunner::new(inner, workdir.clone());

        let mut spec = SubagentSpec::default_for(SubagentType::GeneralPurpose);
        let mut wt_spec = WorktreeSpec::new();
        wt_spec.merge_back = MergeStrategy::CherryPick;
        spec.isolation = Isolation::Worktree(wt_spec);

        let result = runner.spawn(spec, "test".to_string()).await;
        assert!(result.is_ok(), "spawn + cherry-pick 应成功: {result:?}");
    }

    #[tokio::test]
    async fn spawn_with_worktree_merge_commit_succeeds() {
        // merge --no-ff 合并：子 Agent 在 worktree 提交，主分支创建 merge commit。
        let tmp = tempfile::tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
        setup_git_repo(&workdir).await;
        let inner: Arc<dyn SubagentRunner> = Arc::new(CommittingRunner {
            captured: Arc::new(Mutex::new(None)),
        });
        let runner = WorktreeSubagentRunner::new(inner, workdir.clone());

        let mut spec = SubagentSpec::default_for(SubagentType::GeneralPurpose);
        let mut wt_spec = WorktreeSpec::new();
        wt_spec.merge_back = MergeStrategy::MergeCommit;
        spec.isolation = Isolation::Worktree(wt_spec);

        let result = runner.spawn(spec, "test".to_string()).await;
        assert!(result.is_ok(), "spawn + merge-commit 应成功: {result:?}");
    }

    #[tokio::test]
    async fn spawn_with_worktree_cherrypick_empty_branch_still_succeeds() {
        // cherry-pick 一个没有新 commit 的分支会失败，但 spawn 本身不应崩溃
        // （merge 失败只记 warn，不传播错误）。使用 OkRunner（不提交任何内容）。
        let tmp = tempfile::tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
        setup_git_repo(&workdir).await;
        let inner: Arc<dyn SubagentRunner> = Arc::new(OkRunner::default());
        let runner = WorktreeSubagentRunner::new(inner, workdir.clone());

        let mut spec = SubagentSpec::default_for(SubagentType::GeneralPurpose);
        let mut wt_spec = WorktreeSpec::new();
        wt_spec.merge_back = MergeStrategy::CherryPick;
        spec.isolation = Isolation::Worktree(wt_spec);

        // cherry-pick 空 commit 会失败，但 spawn 仍返回 Ok（inner 返回 ok）
        let result = runner.spawn(spec, "test".to_string()).await;
        assert!(result.is_ok(), "merge 失败不应影响 spawn 返回: {result:?}");
    }

    #[tokio::test]
    async fn spawn_with_worktree_merge_commit_empty_branch_still_succeeds() {
        // merge --no-ff 空 worktree 分支会失败，但 spawn 本身不崩溃。
        let tmp = tempfile::tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
        setup_git_repo(&workdir).await;
        let inner: Arc<dyn SubagentRunner> = Arc::new(OkRunner::default());
        let runner = WorktreeSubagentRunner::new(inner, workdir.clone());

        let mut spec = SubagentSpec::default_for(SubagentType::GeneralPurpose);
        let mut wt_spec = WorktreeSpec::new();
        wt_spec.merge_back = MergeStrategy::MergeCommit;
        spec.isolation = Isolation::Worktree(wt_spec);

        let result = runner.spawn(spec, "test".to_string()).await;
        assert!(result.is_ok(), "merge 失败不应影响 spawn 返回: {result:?}");
    }

    #[tokio::test]
    async fn merge_back_none_is_noop() {
        let tmp = tempfile::tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
        setup_git_repo(&workdir).await;
        let inner: Arc<dyn SubagentRunner> = Arc::new(OkRunner::default());
        let runner = WorktreeSubagentRunner::new(inner, workdir);
        // None 策略应直接返回 Ok，不调用任何 git 命令
        let result = runner
            .merge_back("nonexistent-branch", MergeStrategy::None)
            .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn merge_back_cherrypick_nonexistent_branch_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
        setup_git_repo(&workdir).await;
        let inner: Arc<dyn SubagentRunner> = Arc::new(OkRunner::default());
        let runner = WorktreeSubagentRunner::new(inner, workdir);
        // cherry-pick 不存在的分支应失败（并自动 abort）
        let result = runner
            .merge_back("nonexistent-branch-xyz", MergeStrategy::CherryPick)
            .await;
        assert!(result.is_err(), "cherry-pick 不存在分支应失败");
    }

    #[tokio::test]
    async fn merge_back_merge_commit_nonexistent_branch_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
        setup_git_repo(&workdir).await;
        let inner: Arc<dyn SubagentRunner> = Arc::new(OkRunner::default());
        let runner = WorktreeSubagentRunner::new(inner, workdir);
        let result = runner
            .merge_back("nonexistent-branch-xyz", MergeStrategy::MergeCommit)
            .await;
        assert!(result.is_err(), "merge 不存在分支应失败");
    }

    #[tokio::test]
    async fn cleanup_worktree_removes_worktree_and_branch() {
        // 完整创建+清理：验证 cleanup_worktree 删除 worktree 目录和分支。
        let tmp = tempfile::tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
        setup_git_repo(&workdir).await;
        let inner: Arc<dyn SubagentRunner> = Arc::new(OkRunner::default());
        let runner = WorktreeSubagentRunner::new(inner, workdir.clone());

        let branch = "test-cleanup-branch";
        let worktree_path = workdir.join(".minicoding").join("worktrees").join(branch);
        runner
            .create_worktree(branch, &worktree_path)
            .await
            .expect("create_worktree 应成功");

        // 确认 worktree 与分支存在
        assert!(worktree_path.exists(), "worktree 目录应存在");
        assert!(branch_exists(&workdir, branch).await);

        // 清理
        runner.cleanup_worktree(&worktree_path, branch, false).await;

        // worktree 目录应被删除，分支也应被删除
        assert!(!worktree_path.exists(), "worktree 目录应被删除");
        assert!(!branch_exists(&workdir, branch).await, "分支应被删除");
    }

    #[tokio::test]
    async fn create_worktree_failure_due_to_existing_branch() {
        // 已存在的分支名应导致 create_worktree 失败。
        let tmp = tempfile::tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
        setup_git_repo(&workdir).await;
        let inner: Arc<dyn SubagentRunner> = Arc::new(OkRunner::default());
        let runner = WorktreeSubagentRunner::new(inner, workdir.clone());

        let branch = "duplicate-branch";
        let wt_path1 = workdir.join(".minicoding").join("worktrees").join(branch);
        runner
            .create_worktree(branch, &wt_path1)
            .await
            .expect("首次创建应成功");

        // 再次用同名分支创建应失败
        let wt_path2 = workdir.join(".minicoding").join("worktrees").join("other");
        let result = runner.create_worktree(branch, &wt_path2).await;
        assert!(result.is_err(), "重复分支应导致失败");

        // 清理
        runner.cleanup_worktree(&wt_path1, branch, false).await;
    }

    #[tokio::test]
    async fn spawn_propagates_inner_error() {
        // 内部 runner 返回错误时，spawn 应传播（worktree 流程不影响错误传播）。
        let tmp = tempfile::tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
        let inner: Arc<dyn SubagentRunner> =
            Arc::new(minicoding_core::agent::NoopSubagentRunner::new());
        let runner = WorktreeSubagentRunner::new(inner, workdir);
        let spec = SubagentSpec::default_for(SubagentType::GeneralPurpose);
        let result = runner.spawn(spec, "test".to_string()).await;
        assert!(result.is_err());
        // 验证是 Config 错误（来自 NoopSubagentRunner）
        match result.unwrap_err() {
            RuntimeError::Config(msg) => assert!(msg.contains("not configured")),
            other => panic!("expected Config error, got {other:?}"),
        }
    }

    // ---- 测试辅助 ----

    /// 在 `workdir` 中初始化一个 git 仓库并提交一个初始 commit（worktree 操作需要至少一个 commit）。
    async fn setup_git_repo(workdir: &camino::Utf8PathBuf) {
        // git init
        let _ = tokio::process::Command::new("git")
            .arg("init")
            .current_dir(workdir.as_std_path())
            .output()
            .await
            .expect("git init 应成功");

        // 设置本地 user.email/user.name（避免 commit 失败）
        for (k, v) in [("user.email", "test@example.com"), ("user.name", "Test")] {
            let _ = tokio::process::Command::new("git")
                .args(["config", k, v])
                .current_dir(workdir.as_std_path())
                .output()
                .await
                .expect("git config 应成功");
        }

        // 设置 main 为默认分支（避免 master/HEAD 警告）
        let _ = tokio::process::Command::new("git")
            .args(["symbolic-ref", "HEAD", "refs/heads/main"])
            .current_dir(workdir.as_std_path())
            .output()
            .await;

        // 创建初始文件并提交
        let init_file = workdir.join("README.md");
        std::fs::write(init_file.as_std_path(), "initial\n").unwrap();
        let _ = tokio::process::Command::new("git")
            .args(["add", "README.md"])
            .current_dir(workdir.as_std_path())
            .output()
            .await
            .expect("git add 应成功");
        let _ = tokio::process::Command::new("git")
            .args(["commit", "-m", "initial commit"])
            .current_dir(workdir.as_std_path())
            .output()
            .await
            .expect("git commit 应成功");
    }

    /// 检查分支是否存在。
    async fn branch_exists(workdir: &camino::Utf8PathBuf, branch: &str) -> bool {
        let output = tokio::process::Command::new("git")
            .args(["rev-parse", "--verify", branch])
            .current_dir(workdir.as_std_path())
            .output()
            .await
            .expect("git rev-parse 应执行");
        output.status.success()
    }

    /// 获取 `git worktree list` 输出（每行一个 worktree）。
    async fn worktree_list(workdir: &camino::Utf8PathBuf) -> Vec<String> {
        let output = tokio::process::Command::new("git")
            .args(["worktree", "list"])
            .current_dir(workdir.as_std_path())
            .output()
            .await
            .expect("git worktree list 应执行");
        let stdout = String::from_utf8_lossy(&output.stdout);
        stdout.lines().map(String::from).collect()
    }

    /// 成功 runner：恒返回 `SubagentResult::completed("ok", 0)`。
    #[derive(Default)]
    struct OkRunner {
        _phantom: Mutex<()>,
    }

    impl SubagentRunner for OkRunner {
        fn spawn(
            &self,
            _spec: SubagentSpec,
            _input: String,
        ) -> BoxFuture<'_, Result<SubagentResult, RuntimeError>> {
            Box::pin(async move { Ok(SubagentResult::completed("ok".to_string(), 0)) })
        }
    }

    /// 提交 runner：在 `spec.workdir`（worktree 路径）中创建一个文件并提交。
    /// 用于测试 cherry-pick/merge 合并路径（需要 worktree 分支有新 commit），
    /// 同时捕获收到的 `spec.workdir` 供断言（原实现
    /// 在测试进程 CWD 写文件并提交——自欺式验证，从未真正进入 worktree）。
    struct CommittingRunner {
        /// 捕获内层 runner 实际收到的 `spec.workdir`。
        captured: Arc<Mutex<Option<camino::Utf8PathBuf>>>,
    }

    impl SubagentRunner for CommittingRunner {
        fn spawn(
            &self,
            spec: SubagentSpec,
            _input: String,
        ) -> BoxFuture<'_, Result<SubagentResult, RuntimeError>> {
            let captured = self.captured.clone();
            Box::pin(async move {
                //  契约：WorktreeSubagentRunner 必须传入 spec.workdir；
                // 缺失说明装饰器未接线，直接失败暴露问题而非静默在 CWD 提交。
                let Some(workdir) = spec.workdir.clone() else {
                    return Err(RuntimeError::Config(
                        "CommittingRunner: spec.workdir 未设置（worktree 路径必须经 spec 传入）"
                            .to_string(),
                    ));
                };
                *captured.lock().unwrap() = Some(workdir.clone());

                let file = "subagent_artifact.txt";
                std::fs::write(workdir.join(file).as_std_path(), "subagent content\n")
                    .map_err(RuntimeError::Io)?;
                let _ = tokio::process::Command::new("git")
                    .args(["add", file])
                    .current_dir(workdir.as_std_path())
                    .output()
                    .await;
                let _ = tokio::process::Command::new("git")
                    .args(["commit", "-m", "subagent work"])
                    .current_dir(workdir.as_std_path())
                    .output()
                    .await;
                Ok(SubagentResult::completed("committed".to_string(), 10))
            })
        }
    }

    #[tokio::test]
    async fn spawn_with_worktree_passes_worktree_path_as_spec_workdir() {
        //  委托给 inner 的 spec.workdir 必须 == 创建的
        // worktree 路径，且子 Agent 的产物确实落在该目录内。
        let tmp = tempfile::tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
        setup_git_repo(&workdir).await;

        let captured: Arc<Mutex<Option<camino::Utf8PathBuf>>> = Arc::new(Mutex::new(None));
        let inner: Arc<dyn SubagentRunner> = Arc::new(CommittingRunner {
            captured: Arc::clone(&captured),
        });
        let runner = WorktreeSubagentRunner::new(inner, workdir.clone());

        let mut spec = SubagentSpec::default_for(SubagentType::GeneralPurpose);
        let mut wt_spec = WorktreeSpec::new();
        wt_spec.auto_cleanup = false; // 保留 worktree 供事后断言
        wt_spec.merge_back = MergeStrategy::None;
        spec.isolation = Isolation::Worktree(wt_spec);

        let result = runner.spawn(spec, "test".to_string()).await;
        assert!(result.is_ok(), "spawn 应成功: {result:?}");

        let got = captured.lock().unwrap().clone().expect("inner 应收到 spec");
        // worktree 路径形如 {workdir}/.minicoding/worktrees/subagent/<ulid>
        assert!(
            got.starts_with(workdir.join(".minicoding").join("worktrees")),
            "spec.workdir 应指向 worktrees 目录之下: {got}"
        );
        // 子 Agent 产物应真实落在 worktree 内（而非父进程 CWD）
        assert!(
            got.join("subagent_artifact.txt").exists(),
            "子 Agent 产物应存在于 worktree 内: {got}"
        );
    }

    #[tokio::test]
    async fn merge_failure_is_surfaced_in_summary() {
        //  merge_back 失败时 summary 必须前缀注明，
        // 保证父 Agent 可感知（不能只记 warn 且结果照常 completed）。
        let tmp = tempfile::tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
        setup_git_repo(&workdir).await;
        // OkRunner 不产生任何 commit → cherry-pick 空分支必然失败
        let inner: Arc<dyn SubagentRunner> = Arc::new(OkRunner::default());
        let runner = WorktreeSubagentRunner::new(inner, workdir.clone());

        let mut spec = SubagentSpec::default_for(SubagentType::GeneralPurpose);
        let mut wt_spec = WorktreeSpec::new();
        wt_spec.merge_back = MergeStrategy::CherryPick;
        spec.isolation = Isolation::Worktree(wt_spec);

        let result = runner
            .spawn(spec, "test".to_string())
            .await
            .expect("merge 失败不应使 spawn 返回 Err");
        assert!(
            result.summary.contains("合并回主分支失败"),
            "summary 应注明合并失败: {}",
            result.summary
        );
        // 原 inner 结论仍保留在后半段
        assert!(result.summary.contains("ok"), "原 summary 不应被丢弃");
    }

    #[tokio::test]
    async fn worktree_setup_hook_runs_benign_script_and_blocks_blacklisted_script() {
        let tmp = tempfile::tempdir().unwrap();
        let workdir = camino::Utf8PathBuf::from_path_buf(tmp.path().to_owned()).unwrap();
        setup_git_repo(&workdir).await;

        let script_dir = workdir.join(".minicoding");
        std::fs::create_dir_all(script_dir.as_std_path()).unwrap();
        let script_name = if cfg!(windows) {
            "worktree-setup.cmd"
        } else {
            "worktree-setup.sh"
        };
        let script_path = script_dir.join(script_name);

        // 1. 危险脚本必须被 Shell AST 黑名单拦截
        std::fs::write(script_path.as_std_path(), "rm -rf /\n").unwrap();
        let runner = WorktreeSubagentRunner::new(Arc::new(OkRunner::default()), workdir.clone())
            .with_setup_hook(true);
        let err = runner
            .run_setup_hook(&workdir)
            .await
            .expect_err("blacklisted setup hook must be rejected");
        assert!(err.contains("blacklist"), "unexpected error: {err}");

        // 2. 合法初始化脚本在 worktree 内正常执行
        let benign = if cfg!(windows) {
            "@echo ready > hook_ready.txt\r\n"
        } else {
            "echo ready > hook_ready.txt\n"
        };
        std::fs::write(script_path.as_std_path(), benign).unwrap();
        runner
            .run_setup_hook(&workdir)
            .await
            .expect("benign setup hook ok");
        assert!(workdir.join("hook_ready.txt").exists());
    }
}
