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
#[path = "worktree_tests.rs"]
mod tests;
