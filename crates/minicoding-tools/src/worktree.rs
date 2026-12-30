//! Worktree 隔离子 Agent runner 装饰器。
//!
//! 包裹内部 `SubagentRunner`（如 `InProcessSubagentRunner`），在派发前后管理 git worktree 生命周期：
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
//! `spec.workdir` 再委托内层 runner（生产装配为 `InProcessSubagentRunner`）；
//! 内层 runner 构造子 Runtime 时以该字段作为工作目录（`ToolContext::workdir`），
//! 确保子 Agent 仅在隔离 worktree 内读写与执行命令。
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

/// 构造环境白名单化的 git 子进程命令（清空宿主环境变量并禁用外部 hooks/fsmonitor，防止凭证泄漏与仓库钩子注入，C-04）。
/// Worktree git 子命令默认超时（60s，防锁死仓库永久挂起）。
const GIT_WORKTREE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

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
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.as_std_mut().creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd.kill_on_drop(true);
    cmd
}

/// 清洗并校验 worktree 分支前缀（仅保留安全 ASCII 字符，阻断 `-` 选项注入与 `../` 目录穿越）。
fn sanitize_branch_prefix(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "subagent-".to_string()
    } else {
        format!("{trimmed}-")
    }
}

/// 带超时执行 git 子命令，超时自动终止子进程并报错。
async fn run_git_with_timeout(
    cmd: &mut tokio::process::Command,
    label: &str,
) -> Result<std::process::Output, RuntimeError> {
    tokio::time::timeout(GIT_WORKTREE_TIMEOUT, cmd.output())
        .await
        .map_err(|_| {
            RuntimeError::Config(format!(
                "git {label} timed out after {}s",
                GIT_WORKTREE_TIMEOUT.as_secs()
            ))
        })?
        .map_err(RuntimeError::Io)
}

/// Worktree 初始化钩子脚本最大字节上限（32 KiB，C-07 防异常脚本）。
const MAX_SETUP_HOOK_BYTES: u64 = 32 * 1024;
/// Worktree 初始化钩子 stderr 捕获上限（32 KiB，C-07 防海量日志 OOM）。
const SETUP_HOOK_STDERR_CAP: usize = 32 * 1024;
/// Worktree 初始化钩子执行超时（30s）。
const SETUP_HOOK_TIMEOUT_SECS: u64 = 30;

/// 根据平台与脚本扩展名构造 worktree setup hook 子进程命令（Windows 隐藏控制台窗口）。
fn build_setup_hook_command(script_path: &camino::Utf8Path) -> tokio::process::Command {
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
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.as_std_mut().creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
}

/// 并发有界读取子进程 stderr（委托 `minicoding_core::util::read_pipe_capped` 单一事实源，防 SIGPIPE 与 OOM）。
async fn read_stderr_capped(pipe: Option<tokio::process::ChildStderr>, cap: usize) -> Vec<u8> {
    let Some(mut r) = pipe else {
        return Vec::new();
    };
    minicoding_core::util::read_pipe_capped(&mut r, cap).await.0
}

/// 限时（2s）排空 worktree setup hook 的 stderr 管道；超时强杀进程组并 `abort` 防孤儿孙进程握管挂起（C-07）。
async fn drain_setup_hook_stderr(
    mut stderr_task: tokio::task::JoinHandle<Vec<u8>>,
    child_pid: Option<u32>,
) -> Vec<u8> {
    match tokio::time::timeout(std::time::Duration::from_secs(2), &mut stderr_task).await {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(_)) => Vec::new(),
        Err(_) => {
            kill_setup_hook_group(child_pid);
            stderr_task.abort();
            Vec::new()
        }
    }
}

/// Unix 平台按进程组发送 `SIGKILL` 回收超时或握管孙进程；非 Unix 为空操作。
fn kill_setup_hook_group(child_pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = child_pid
        && let Ok(pgid) = i32::try_from(pid)
        && pgid > 0
    {
        unsafe {
            let _ = libc::killpg(pgid, libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    let _ = child_pid;
}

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

/// 清理 git worktree 与分支（供正常收尾与取消守卫共享）。
async fn cleanup_worktree_dirs(
    workdir: &camino::Utf8PathBuf,
    worktree_path: &camino::Utf8PathBuf,
    branch: &str,
    keep_branch: bool,
) {
    let mut rm_cmd = git_cmd(workdir);
    rm_cmd.args([
        "worktree",
        "remove",
        "--force",
        "--",
        worktree_path.as_str(),
    ]);
    let _ = run_git_with_timeout(&mut rm_cmd, "worktree remove").await;

    if keep_branch {
        tracing::warn!(
            branch = %branch,
            "merge 失败：保留分支（含未合并提交），跳过 branch -D"
        );
        return;
    }

    let mut br_cmd = git_cmd(workdir);
    br_cmd.args(["branch", "-D", "--", branch]);
    let _ = run_git_with_timeout(&mut br_cmd, "branch -D").await;
}

/// 取消安全守卫：若父 turn 取消导致 `WorktreeSubagentRunner::spawn` Future 在内层执行期间提前 Drop，
/// 后台自动回收临时 worktree 与分支，防止孤儿目录和分支永久泄漏。
struct WorktreeCancelGuard {
    workdir: camino::Utf8PathBuf,
    worktree_path: camino::Utf8PathBuf,
    branch: String,
    armed: bool,
}

impl Drop for WorktreeCancelGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let workdir = self.workdir.clone();
        let worktree_path = self.worktree_path.clone();
        let branch = self.branch.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                cleanup_worktree_dirs(&workdir, &worktree_path, &branch, false).await;
                tracing::info!(branch = %branch, "worktree 取消守卫已异步清理孤儿目录与分支");
            });
        }
    }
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

    /// 显式开启或关闭 `.minicoding/worktree-setup` 初始化钩子。
    #[must_use]
    pub const fn with_setup_hook(mut self, allow: bool) -> Self {
        self.allow_setup_hook = allow;
        self
    }

    /// 定位并校验受控的 `.minicoding/worktree-setup` 脚本（拒绝目录或脚本符号链接及超限文件，C-03/C-07）。
    async fn resolve_setup_hook_script(&self) -> Result<Option<camino::Utf8PathBuf>, String> {
        let minicoding_dir = self.workdir.join(".minicoding");
        let Ok(dir_meta) = tokio::fs::symlink_metadata(minicoding_dir.as_std_path()).await else {
            return Ok(None);
        };
        if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
            return Err(format!(
                "refusing symlink or non-directory .minicoding dir: {minicoding_dir}"
            ));
        }
        let script_path = if cfg!(windows) {
            let cmd_script = minicoding_dir.join("worktree-setup.cmd");
            if tokio::fs::symlink_metadata(cmd_script.as_std_path())
                .await
                .is_ok()
            {
                cmd_script
            } else {
                minicoding_dir.join("worktree-setup.ps1")
            }
        } else {
            minicoding_dir.join("worktree-setup.sh")
        };
        let Ok(meta) = tokio::fs::symlink_metadata(script_path.as_std_path()).await else {
            return Ok(None);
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
        Ok(Some(script_path))
    }

    /// 若已启用 `allow_setup_hook` 且存在受控初始化脚本，经 Shell AST 黑名单校验后以
    /// `SAFE_ENV_WHITELIST` 与 30s 超时执行（如软链依赖缓存、复制 `.env.example`）。
    async fn run_setup_hook(&self, worktree_path: &camino::Utf8Path) -> Result<(), String> {
        if !self.allow_setup_hook {
            return Ok(());
        }
        let Some(script_path) = self.resolve_setup_hook_script().await? else {
            return Ok(());
        };
        let script_for_read = script_path.clone();
        // 严格有界读取（超 32 KiB 或非 UTF-8 直接报错），防止截断导致 L0 黑名单漏检脚本尾部命令（C-07）。
        let content = tokio::task::spawn_blocking(move || {
            minicoding_core::util::read_file_strict_bounded_utf8(
                script_for_read.as_std_path(),
                usize::try_from(MAX_SETUP_HOOK_BYTES).unwrap_or(32 * 1024),
            )
        })
        .await
        .map_err(|e| format!("worktree setup hook read join error: {e}"))?
        .map_err(|e| format!("failed to read worktree setup hook: {e}"))?;
        if minicoding_core::policy::is_shell_command_blacklisted(&content) {
            return Err(
                "worktree setup hook blocked by L0 Shell AST security blacklist".to_string(),
            );
        }

        let mut cmd = build_setup_hook_command(&script_path);
        cmd.current_dir(worktree_path.as_std_path())
            .env_clear()
            .envs(minicoding_core::tool::sanitized_env())
            .env("MINICODING_MAIN_WORKDIR", self.workdir.as_str())
            .env("MINICODING_WORKTREE_DIR", worktree_path.as_str())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.as_std_mut().process_group(0);
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("worktree setup hook spawn error: {e}"))?;
        let child_pid = child.id();
        let stderr_pipe = child.stderr.take();
        // 有界读取 stderr（上限 32 KiB），并加 2s 排空宽限超时防孤儿孙进程握管挂起（C-07）。
        let stderr_task = tokio::spawn(read_stderr_capped(stderr_pipe, SETUP_HOOK_STDERR_CAP));

        match tokio::time::timeout(
            std::time::Duration::from_secs(SETUP_HOOK_TIMEOUT_SECS),
            child.wait(),
        )
        .await
        {
            Ok(Ok(status)) if status.success() => {
                let _ = drain_setup_hook_stderr(stderr_task, child_pid).await;
                tracing::info!(script = %script_path, worktree = %worktree_path, "worktree setup hook succeeded");
                Ok(())
            }
            Ok(Ok(status)) => {
                let stderr = drain_setup_hook_stderr(stderr_task, child_pid).await;
                let safe_stderr =
                    minicoding_core::policy::redact(String::from_utf8_lossy(&stderr).trim());
                Err(format!(
                    "worktree setup hook exited with {:?}: {safe_stderr}",
                    status.code(),
                ))
            }
            Ok(Err(e)) => {
                kill_setup_hook_group(child_pid);
                stderr_task.abort();
                Err(format!("worktree setup hook wait error: {e}"))
            }
            Err(_) => {
                kill_setup_hook_group(child_pid);
                let _ = child.start_kill();
                stderr_task.abort();
                Err(format!(
                    "worktree setup hook timed out after {SETUP_HOOK_TIMEOUT_SECS}s"
                ))
            }
        }
    }

    /// 检查 `workdir` 是否是 git 仓库。
    async fn is_git_repo(&self) -> bool {
        let mut cmd = git_cmd(&self.workdir);
        cmd.arg("rev-parse").arg("--is-inside-work-tree");
        matches!(run_git_with_timeout(&mut cmd, "rev-parse").await, Ok(o) if o.status.success())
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

        let mut cmd = git_cmd(&self.workdir);
        cmd.args([
            "worktree",
            "add",
            "-b",
            branch,
            "--",
            worktree_path.as_str(),
        ]);
        let output = run_git_with_timeout(&mut cmd, "worktree add").await?;

        if !output.status.success() {
            let stderr =
                minicoding_core::policy::redact(String::from_utf8_lossy(&output.stderr).trim());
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
        cleanup_worktree_dirs(&self.workdir, worktree_path, branch, keep_branch).await;
    }

    /// 按 `merge_back` 策略合并改动回主 worktree。
    async fn merge_back(&self, branch: &str, strategy: MergeStrategy) -> Result<(), RuntimeError> {
        match strategy {
            MergeStrategy::None => Ok(()),
            MergeStrategy::CherryPick => {
                // Apply the full commit range `HEAD..<branch>` so multi-commit subagent work is preserved.
                let range = format!("HEAD..{branch}");
                let mut cmd = git_cmd(&self.workdir);
                cmd.args(["cherry-pick", &range]);
                let output = run_git_with_timeout(&mut cmd, "cherry-pick").await?;
                if !output.status.success() {
                    let stderr = minicoding_core::policy::redact(
                        String::from_utf8_lossy(&output.stderr).trim(),
                    );
                    let mut abort_cmd = git_cmd(&self.workdir);
                    abort_cmd.args(["cherry-pick", "--abort"]);
                    let _ = run_git_with_timeout(&mut abort_cmd, "cherry-pick --abort").await;
                    return Err(RuntimeError::Config(format!(
                        "cherry-pick 失败（已 abort）: {stderr}"
                    )));
                }
                Ok(())
            }
            MergeStrategy::MergeCommit => {
                let mut cmd = git_cmd(&self.workdir);
                cmd.args([
                    "merge",
                    "--no-ff",
                    branch,
                    "-m",
                    &format!("merge subagent branch {branch}"),
                ]);
                let output = run_git_with_timeout(&mut cmd, "merge").await?;
                if !output.status.success() {
                    let stderr = minicoding_core::policy::redact(
                        String::from_utf8_lossy(&output.stderr).trim(),
                    );
                    let mut abort_cmd = git_cmd(&self.workdir);
                    abort_cmd.args(["merge", "--abort"]);
                    let _ = run_git_with_timeout(&mut abort_cmd, "merge --abort").await;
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
                        // 生成分支名（先清洗前缀防 `-` 选项注入 / `../` 目录穿越，再拼 ULID 避免冲突）
                        let safe_prefix = sanitize_branch_prefix(&wt_spec.branch_prefix);
                        let branch = format!("{safe_prefix}{}", ulid::Ulid::new());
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

            // 挂载取消安全守卫：内层执行期间若父 turn 取消（Future Drop），自动回收 worktree + 分支。
            let mut cancel_guard = worktree_info
                .as_ref()
                .filter(|(_, _, wt_spec)| wt_spec.auto_cleanup)
                .map(|(wt_path, branch, _)| WorktreeCancelGuard {
                    workdir: self.workdir.clone(),
                    worktree_path: wt_path.clone(),
                    branch: branch.clone(),
                    armed: true,
                });

            // 委托内部 runner 执行
            let mut result = self.inner.spawn(spec, input).await;

            // 正常返回后解除取消守卫，交由下方合并与清理逻辑精准处理 `keep_branch`。
            if let Some(guard) = cancel_guard.as_mut() {
                guard.armed = false;
            }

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
