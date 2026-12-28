//! `git.apply`：应用 patch 到 worktree。
//!
//! 通过 `git apply --whitespace=nowarn` 应用 unified diff。patch 内容经 stdin
//! 传入（避免命令行长度限制）。`SideEffect::FileWrite`（修改文件，经权限审批）。

use minicoding_core::model::{SideEffect, ToolError, ToolResult, ToolSchema};
use minicoding_core::provider::BoxFuture;
use minicoding_core::tool::{RenderIntent, Tool};
use tokio::process::Command;

/// 最大允许的 unified diff 补丁大小（4 MiB，防超大补丁引发内存放大，C-07）。
const MAX_PATCH_BYTES: usize = 4 * 1024 * 1024;

/// Validate all target paths and file modes in a unified diff patch.
///
/// Rejects absolute paths, parent traversal (`..`), Windows drive prefixes,
/// VCS metadata directories (`.git`/`.hg`/`.svn`), and symlink mode `120000`.
#[cfg(test)]
fn validate_patch_paths(patch: &str) -> Result<(), ToolError> {
    extract_and_validate_patch_targets(patch).map(|_| ())
}

/// 解析 unified diff hunk 头部 `@@ -old_start[,old_count] +new_start[,new_count] @@`，
/// 返回 `(old_count, new_count)`（省略 count 时按标准 diff 语义默认为 1）。
fn parse_hunk_header(line: &str) -> Option<(usize, usize)> {
    let rest = line.strip_prefix("@@ -")?;
    let end = rest.find(" @@")?;
    let range_spec = &rest[..end];
    let (old_part, new_part) = range_spec.split_once(" +")?;
    let parse_count = |part: &str| -> Option<usize> {
        match part.split_once(',') {
            Some((start, count)) => {
                let _ = start.parse::<usize>().ok()?;
                count.parse::<usize>().ok()
            }
            None => {
                let _ = part.parse::<usize>().ok()?;
                Some(1)
            }
        }
    };
    Some((parse_count(old_part)?, parse_count(new_part)?))
}

fn extract_and_validate_patch_targets(patch: &str) -> Result<Vec<String>, ToolError> {
    if patch.len() > MAX_PATCH_BYTES {
        return Err(ToolError::InvalidInput(format!(
            "patch exceeds {} MiB limit ({} bytes)",
            MAX_PATCH_BYTES / (1024 * 1024),
            patch.len()
        )));
    }
    let mut bad: Option<String> = None;
    let mut targets: Vec<String> = Vec::new();
    let mut saw_file_header = false;
    let mut old_rem = 0usize;
    let mut new_rem = 0usize;
    'outer: for line in patch.lines() {
        // Hunk 正文内按精确剩余行数消费 context/delete/add，避免将合法删除的 Markdown/YAML/SQL
        // `-- ` 行（呈现为 `--- ...`）或新增的 `++ ` 行误判为文件头；
        // 遇到非 hunk 前缀行或剩余行数耗尽时立即退出 hunk 状态并按文件头 fail-closed 校验，杜绝偷渡攻击。
        if old_rem > 0 || new_rem > 0 {
            if line.starts_with(' ') && old_rem > 0 && new_rem > 0 {
                old_rem -= 1;
                new_rem -= 1;
                continue;
            }
            if line.is_empty() && old_rem > 0 && new_rem > 0 {
                old_rem -= 1;
                new_rem -= 1;
                continue;
            }
            if line.starts_with('-') && old_rem > 0 {
                old_rem -= 1;
                continue;
            }
            if line.starts_with('+') && new_rem > 0 {
                new_rem -= 1;
                continue;
            }
            if line.starts_with("\\ ") {
                continue;
            }
            old_rem = 0;
            new_rem = 0;
        }
        if saw_file_header && let Some((oc, nc)) = parse_hunk_header(line) {
            old_rem = oc;
            new_rem = nc;
            continue;
        }
        let trimmed = line.trim();
        if matches!(
            trimmed,
            "new file mode 120000"
                | "old file mode 120000"
                | "deleted file mode 120000"
                | "new mode 120000"
                | "old mode 120000"
                | "mode 120000"
        ) {
            bad = Some(trimmed.to_string());
            break 'outer;
        }
        let target = if let Some(rest) = line.strip_prefix("--- ") {
            Some(rest.trim())
        } else if let Some(rest) = line.strip_prefix("+++ ") {
            Some(rest.trim())
        } else if let Some(rest) = line
            .strip_prefix("rename from ")
            .or_else(|| line.strip_prefix("rename to "))
            .or_else(|| line.strip_prefix("copy from "))
            .or_else(|| line.strip_prefix("copy to "))
        {
            Some(rest.trim())
        } else if let Some(rest) = line.strip_prefix("diff --git ") {
            let mut parts = rest.split_whitespace().take(2).map(str::trim);
            let (a, b) = (parts.next(), parts.next());
            let a_ok = a.is_some_and(patch_side_target_valid);
            let b_ok = b.is_some_and(patch_side_target_valid);
            if !a_ok || !b_ok {
                bad = Some(rest.to_string());
                break 'outer;
            }
            for side in [a, b].into_iter().flatten() {
                if let Some(rel) = normalize_patch_target(side) {
                    targets.push(rel);
                }
            }
            saw_file_header = true;
            continue;
        } else {
            continue;
        };
        let Some(raw) = target else { continue };
        let raw = raw.split('\t').next().unwrap_or(raw);
        if !patch_side_target_valid(raw) {
            bad = Some(raw.to_string());
            break 'outer;
        }
        saw_file_header = true;
        if let Some(rel) = normalize_patch_target(raw) {
            targets.push(rel);
        }
    }
    match bad {
        Some(p) => Err(ToolError::InvalidInput(format!(
            "patch target rejected: `{p}` (only relative non-VCS files inside workdir are allowed)"
        ))),
        None => Ok(targets),
    }
}

fn normalize_patch_target(raw: &str) -> Option<String> {
    if raw == "/dev/null" {
        return None;
    }
    let rel = raw
        .strip_prefix("a/")
        .or_else(|| raw.strip_prefix("b/"))
        .unwrap_or(raw);
    (!rel.is_empty()).then(|| rel.to_string())
}

/// 检查补丁目标路径及其所有父级组件在工作区内均不为符号链接，防止通过既有符号链接逃逸工作区（C-03）。
fn validate_patch_targets_no_symlink_escape(
    workdir: &camino::Utf8Path,
    targets: &[String],
) -> Result<(), ToolError> {
    let base = workdir.as_std_path();
    for rel in targets {
        let mut cursor = base.to_path_buf();
        for seg in rel.split('/').filter(|s| !s.is_empty() && *s != ".") {
            cursor.push(seg);
            if let Ok(meta) = std::fs::symlink_metadata(&cursor)
                && meta.file_type().is_symlink()
            {
                return Err(ToolError::PathEscaped(format!(
                    "patch target traverses or hits symlink `{rel}`"
                )));
            }
        }
    }
    Ok(())
}

fn patch_side_target_valid(raw: &str) -> bool {
    if raw.starts_with('"') {
        return false;
    }
    if raw == "/dev/null" {
        return true;
    }
    let rel = raw
        .strip_prefix("a/")
        .or_else(|| raw.strip_prefix("b/"))
        .unwrap_or(raw);
    let has_drive_prefix = rel.as_bytes().get(1) == Some(&b':');
    let touches_vcs = rel.split('/').any(|seg| {
        let lower = seg.to_ascii_lowercase();
        let trimmed = lower.trim_end_matches(['.', ' ']);
        matches!(trimmed, ".git" | ".hg" | ".svn")
    });
    !(rel.starts_with('/')
        || has_drive_prefix
        || touches_vcs
        || rel.split('/').any(|seg| seg == "..")
        || rel.contains('\\')
        || rel.is_empty())
}

/// `git.apply` 工具。
pub struct GitApply {
    schema: ToolSchema,
}

impl GitApply {
    #[must_use]
    pub fn new() -> Self {
        let schema = ToolSchema {
            name: "git.apply".into(),
            description:
                "应用 unified diff patch 到 worktree（git apply）。patch 内容经 stdin 传入。".into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "patch": {
                        "type": "string",
                        "description": "unified diff patch 内容"
                    }
                },
                "required": ["patch"]
            }),
        };
        Self { schema }
    }
}

impl Default for GitApply {
    fn default() -> Self {
        Self::new()
    }
}

impl Tool for GitApply {
    fn name(&self) -> &str {
        &self.schema.name
    }
    fn schema(&self) -> &ToolSchema {
        &self.schema
    }
    fn side_effect(&self) -> SideEffect {
        SideEffect::FileWrite
    }

    #[allow(clippy::too_many_lines)]
    fn execute(
        &self,
        params: serde_json::Value,
        ctx: &minicoding_core::tool::ToolContext,
    ) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
        let workdir = ctx.workdir.clone();
        let env = ctx.env.clone();
        let timeout = ctx.timeout;
        let canceller = ctx.canceller.clone();
        let max_output_bytes = ctx.max_output_bytes.min(256 * 1024);
        let sandbox_driver = ctx.sandbox_driver.clone();
        let sandbox_policy = ctx.sandbox_policy.clone();
        Box::pin(async move {
            let patch: String = params
                .get("patch")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ToolError::InvalidInput("patch 缺失".into()))?
                .to_string();
            let targets = extract_and_validate_patch_targets(&patch)?;
            let wd_for_check = workdir.clone();
            tokio::task::spawn_blocking(move || {
                validate_patch_targets_no_symlink_escape(&wd_for_check, &targets)
            })
            .await
            .map_err(|e| ToolError::Exec(format!("patch target check failed: {e}")))??;

            // 若当前 OS 沙箱驱动支持原生隔离启动（如 Win10/11 AppContainer `CreateProcessW`），
            // 直接经带 `pipe_stdin = true` 的原生沙箱执行 `git apply`，使 Windows 同样享 Tier 2 强隔离。
            if let (Some(driver), Some(policy)) = (sandbox_driver.as_ref(), sandbox_policy.as_ref())
            {
                if canceller.is_cancelled() {
                    return Err(ToolError::Cancelled);
                }
                let spec = minicoding_core::sandbox::SandboxedCommandSpec {
                    program: "git".to_string(),
                    args: vec![
                        "-c".to_string(),
                        "core.fsmonitor=false".to_string(),
                        "-c".to_string(),
                        "core.hooksPath=/dev/null".to_string(),
                        "apply".to_string(),
                        "--whitespace=nowarn".to_string(),
                    ],
                    workdir: workdir.clone(),
                    env: env.clone(),
                    pipe_stdin: true,
                };
                let driver_bg = std::sync::Arc::clone(driver);
                let policy_bg = policy.clone();
                let maybe_proc = tokio::task::spawn_blocking(move || {
                    driver_bg.spawn_sandboxed(&policy_bg, &spec)
                })
                .await
                .map_err(|e| ToolError::Exec(format!("sandbox spawn join failed: {e}")))?
                .map_err(|e| ToolError::Exec(format!("sandbox spawn failed: {e}")))?;
                if let Some(proc) = maybe_proc {
                    return apply_patch_in_sandboxed_process(
                        proc,
                        patch,
                        timeout,
                        max_output_bytes,
                        canceller,
                    )
                    .await;
                }
            }

            let mut cmd = Command::new("git");
            cmd.current_dir(workdir.as_std_path());
            cmd.args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=/dev/null",
                "apply",
                "--whitespace=nowarn",
            ]);
            cmd.env_clear();
            cmd.envs(&env);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                cmd.as_std_mut().creation_flags(0x0800_0000); // CREATE_NO_WINDOW
            }
            #[cfg(windows)]
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

            // 在 stdio 配置前应用 OS 沙箱，兼容 bwrap 包装替换 `*cmd`。
            let has_sandbox = sandbox_driver.is_some() && sandbox_policy.is_some();
            let mut spawn_handle = None;
            if let (Some(driver), Some(policy)) = (sandbox_driver.as_ref(), sandbox_policy.as_ref())
            {
                spawn_handle = Some(
                    driver
                        .apply(policy, cmd.as_std_mut())
                        .map_err(|e| ToolError::Exec(format!("sandbox apply failed: {e}")))?,
                );
            }

            cmd.stdin(std::process::Stdio::piped());
            cmd.stdout(std::process::Stdio::piped());
            cmd.stderr(std::process::Stdio::piped());
            cmd.kill_on_drop(true);

            let mut child = cmd
                .spawn()
                .map_err(|e| ToolError::Exec(format!("git apply spawn 失败: {e}")))?;

            if has_sandbox
                && let Some(driver) = sandbox_driver.as_ref()
                && let Some(pid) = child.id()
            {
                let mut handle = spawn_handle.take().unwrap_or_default();
                driver.post_spawn(&mut handle, pid).map_err(|e| {
                    let _ = child.start_kill();
                    ToolError::Exec(format!("sandbox post_spawn failed: {e}"))
                })?;
            }

            // 并发写 stdin 与有界读取 stdout/stderr（防大 patch + 大 stderr 引发经典管道死锁与 OOM，C-07），
            // 同时监听协作取消与超时窗口。
            let stdin_pipe = child.stdin.take();
            let stdout_pipe = child.stdout.take();
            let stderr_pipe = child.stderr.take();
            let stdin_task = tokio::spawn(async move {
                if let Some(mut stdin) = stdin_pipe {
                    use tokio::io::AsyncWriteExt;
                    let _ = stdin.write_all(patch.as_bytes()).await;
                    let _ = stdin.shutdown().await;
                }
            });
            let stdout_task =
                tokio::spawn(async move { read_pipe_capped(stdout_pipe, max_output_bytes).await });
            let stderr_task =
                tokio::spawn(async move { read_pipe_capped(stderr_pipe, max_output_bytes).await });

            let status = tokio::select! {
                () = canceller.cancelled() => {
                    let _ = child.start_kill();
                    stdin_task.abort();
                    stdout_task.abort();
                    stderr_task.abort();
                    return Err(ToolError::Cancelled);
                }
                waited = tokio::time::timeout(timeout, child.wait()) => {
                    match waited {
                        Err(elapsed) => {
                            let _ = child.start_kill();
                            stdin_task.abort();
                            stdout_task.abort();
                            stderr_task.abort();
                            return Ok(ToolResult::err_text(format!(
                                "git apply 执行超时（超过 {elapsed:?}），子进程已终止"
                            )));
                        }
                        Ok(Err(e)) => {
                            stdin_task.abort();
                            stdout_task.abort();
                            stderr_task.abort();
                            return Err(ToolError::Exec(format!("git apply 等待失败: {e}")));
                        }
                        Ok(Ok(s)) => s,
                    }
                }
            };
            let _ = stdin_task.await;
            let _ = stdout_task.await;
            let stderr_bytes = stderr_task.await.unwrap_or_default();
            if !status.success() {
                let safe_stderr =
                    minicoding_core::policy::redact(&String::from_utf8_lossy(&stderr_bytes));
                return Err(ToolError::Exec(format!(
                    "git apply 失败 (exit {}): {safe_stderr}",
                    status.code().unwrap_or(-1),
                )));
            }
            Ok(ToolResult::ok_text("patch 已应用"))
        })
    }

    /// 渲染意图：应用确认消息，文本直出。
    fn render_output(&self, result: &ToolResult) -> RenderIntent {
        RenderIntent::default_for(result)
    }
}

/// 通过驱动原生沙箱进程（如 Win10/11 `AppContainer`）喂入补丁并有界读取 stderr/stdout，支持超时与协作取消。
async fn apply_patch_in_sandboxed_process(
    mut proc: minicoding_core::sandbox::SandboxedProcess,
    patch: String,
    timeout: std::time::Duration,
    max_output_bytes: usize,
    canceller: minicoding_core::tool::CancellationToken,
) -> Result<ToolResult, ToolError> {
    let stdin_file = proc.stdin.take();
    let stdout_file = proc.stdout.take();
    let stderr_file = proc.stderr.take();
    let handle = std::sync::Arc::new(proc.handle);

    let stdin_task = tokio::task::spawn_blocking(move || {
        if let Some(mut f) = stdin_file {
            use std::io::Write as _;
            let _ = f.write_all(patch.as_bytes());
        }
    });
    let stdout_task =
        tokio::task::spawn_blocking(move || read_std_pipe_capped(stdout_file, max_output_bytes));
    let stderr_task =
        tokio::task::spawn_blocking(move || read_std_pipe_capped(stderr_file, max_output_bytes));
    let wait_handle = std::sync::Arc::clone(&handle);
    let mut wait_task = tokio::task::spawn_blocking(move || wait_handle.wait_exit_code());

    let exit_code = tokio::select! {
        () = canceller.cancelled() => {
            let _ = handle.kill();
            stdin_task.abort();
            stdout_task.abort();
            stderr_task.abort();
            wait_task.abort();
            return Err(ToolError::Cancelled);
        }
        waited = tokio::time::timeout(timeout, &mut wait_task) => {
            match waited {
                Ok(Ok(Ok(code))) => code,
                Ok(Ok(Err(e))) => {
                    let _ = handle.kill();
                    stdin_task.abort();
                    stdout_task.abort();
                    stderr_task.abort();
                    return Err(ToolError::Exec(format!("git apply 沙箱等待失败: {e}")));
                }
                Ok(Err(e)) => {
                    let _ = handle.kill();
                    stdin_task.abort();
                    stdout_task.abort();
                    stderr_task.abort();
                    return Err(ToolError::Exec(format!("git apply 等待任务异常: {e}")));
                }
                Err(elapsed) => {
                    let _ = handle.kill();
                    stdin_task.abort();
                    stdout_task.abort();
                    stderr_task.abort();
                    return Ok(ToolResult::err_text(format!(
                        "git apply 执行超时（超过 {elapsed:?}），子进程已终止"
                    )));
                }
            }
        }
    };

    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), stdin_task).await;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), stdout_task).await;
    let stderr_bytes = tokio::time::timeout(std::time::Duration::from_secs(2), stderr_task)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    if exit_code != Some(0) {
        let safe_stderr = minicoding_core::policy::redact(&String::from_utf8_lossy(&stderr_bytes));
        return Err(ToolError::Exec(format!(
            "git apply 失败 (exit {}): {safe_stderr}",
            exit_code.unwrap_or(-1),
        )));
    }
    Ok(ToolResult::ok_text("patch 已应用"))
}

fn read_std_pipe_capped(pipe: Option<std::fs::File>, cap: usize) -> Vec<u8> {
    use std::io::Read as _;
    let Some(mut f) = pipe else {
        return Vec::new();
    };
    let mut buf = Vec::with_capacity(cap.min(64 * 1024));
    let mut chunk = [0u8; 8192];
    loop {
        match f.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if buf.len() < cap {
                    let take = n.min(cap - buf.len());
                    buf.extend_from_slice(&chunk[..take]);
                }
            }
        }
    }
    buf
}

/// 带字节上限的异步管道读取（委托 `minicoding_core::util::read_pipe_capped` 单一事实源，C-07）。
async fn read_pipe_capped<R: tokio::io::AsyncRead + Unpin>(pipe: Option<R>, cap: usize) -> Vec<u8> {
    let Some(mut r) = pipe else {
        return Vec::new();
    };
    minicoding_core::util::read_pipe_capped(&mut r, cap).await.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use minicoding_core::tool::ToolContext;
    use std::collections::HashMap;
    use std::process::Command;

    fn make_ctx(workdir: &str) -> ToolContext {
        let mut env = HashMap::new();
        // git 需要 PATH 来找到二进制
        if let Ok(path) = std::env::var("PATH") {
            env.insert("PATH".to_string(), path);
        }
        if let Ok(home) = std::env::var("HOME") {
            env.insert("HOME".to_string(), home);
        }
        ToolContext {
            workdir: workdir.into(),
            session_id: "test".to_string(),
            env,
            ..ToolContext::new(workdir.into(), "test".to_string())
        }
    }

    fn init_git_repo(dir: &std::path::Path) {
        Command::new("git")
            .arg("init")
            .current_dir(dir)
            .output()
            .expect("git init");
        Command::new("git")
            .args(["config", "user.email", "test@test.com"])
            .current_dir(dir)
            .output()
            .expect("git config email");
        Command::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(dir)
            .output()
            .expect("git config name");
    }

    #[tokio::test]
    async fn apply_missing_patch_returns_invalid_input() {
        let tool = GitApply::new();
        let result = tool.execute(serde_json::json!({}), &make_ctx("/tmp")).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput(_)));
    }

    #[test]
    fn patch_with_parent_dir_target_rejected() {
        // ../ 越界目标 → 拒绝
        let patch = "--- a/../etc/passwd\n+++ b/../etc/passwd\n@@ -1 +1 @@\n-x\n+y\n";
        assert!(validate_patch_paths(patch).is_err());
    }

    #[test]
    fn patch_with_absolute_target_rejected() {
        let patch = "--- /etc/passwd\n+++ /etc/passwd\n@@ -1 +1 @@\n-x\n+y\n";
        assert!(validate_patch_paths(patch).is_err());
    }

    #[test]
    fn patch_with_devnull_and_relative_targets_accepted() {
        // 新增文件：--- 端为 /dev/null，+++ 端为相对路径 → 放行
        let patch = "--- /dev/null\n+++ b/new_file.txt\n@@ -0,0 +1 @@\n+hello\n";
        assert!(validate_patch_paths(patch).is_ok());
    }

    #[test]
    fn patch_with_escaping_diff_git_line_rejected() {
        // git 以 `diff --git` 行为准——攻击者
        // 可把 ---/+++ 行放合法路径、diff --git 行放 ../ 越界路径绕过校验。
        let patch = "\
diff --git a/../etc/passwd b/../etc/passwd
--- a/etc/passwd
+++ b/etc/passwd
@@ -1 +1 @@
-root:x:0:0:root:/root:/bin/bash
-root2:x:0:0:root:/root:/bin/bash
";
        assert!(
            validate_patch_paths(patch).is_err(),
            "diff --git 行越界必须拒绝"
        );
    }

    #[test]
    fn patch_with_absolute_diff_git_line_rejected() {
        let patch = "\
diff --git a//etc/passwd b//etc/passwd
--- a/etc/passwd
+++ b/etc/passwd
@@ -1 +1 @@
-a
-b
";
        assert!(validate_patch_paths(patch).is_err(), "绝对路径必须拒绝");
    }

    #[test]
    fn patch_with_normal_diff_git_line_accepted() {
        let patch = "\
diff --git a/src/main.rs b/src/main.rs
--- a/src/main.rs
+++ b/src/main.rs
@@ -1 +1 @@
-old
-new
";
        assert!(validate_patch_paths(patch).is_ok());
    }

    #[tokio::test]
    async fn apply_valid_patch_succeeds() {
        let dir = tempfile::tempdir().expect("tempdir");
        init_git_repo(dir.path());

        // 创建初始文件并提交
        let file_path = dir.path().join("test.txt");
        std::fs::write(&file_path, "hello\n").expect("write");
        Command::new("git")
            .args(["add", "test.txt"])
            .current_dir(dir.path())
            .output()
            .expect("git add");
        Command::new("git")
            .args(["commit", "-m", "init"])
            .current_dir(dir.path())
            .output()
            .expect("git commit");

        // 修改文件后生成 patch
        std::fs::write(&file_path, "hello world\n").expect("write modified");
        let diff_output = Command::new("git")
            .args(["diff"])
            .current_dir(dir.path())
            .output()
            .expect("git diff");
        let patch = String::from_utf8_lossy(&diff_output.stdout).to_string();

        // 重置文件到原始状态
        std::fs::write(&file_path, "hello\n").expect("write reset");

        // 应用 patch
        let tool = GitApply::new();
        let ctx = make_ctx(dir.path().to_str().unwrap());
        let result = tool
            .execute(serde_json::json!({"patch": patch}), &ctx)
            .await;
        assert!(result.is_ok(), "apply should succeed: {result:?}");

        // 验证文件已修改（规范化行尾：Windows 下 git 可能把 LF 转 CRLF）
        let content = std::fs::read_to_string(&file_path).expect("read");
        let normalized = content.replace("\r\n", "\n");
        assert_eq!(normalized, "hello world\n");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn apply_timeout_returns_error_result() {
        // ctx.timeout 耗尽 → is_error=true 的工具错误文本
        // （而非 Err 或无限挂起）。用 PATH shim 注入一个"永远挂起"的假 git，
        // 保证确定性（真实 git 在小窗口内可能先完成，存在竞态）。
        use std::collections::HashMap;
        use std::os::unix::fs::PermissionsExt;

        let repo = tempfile::tempdir().expect("repo tmpdir");
        init_git_repo(repo.path());
        let shim = tempfile::tempdir().expect("shim tmpdir");
        let fake_git = shim.path().join("git");
        std::fs::write(&fake_git, "#!/bin/sh\nwhile true; do :; done\n").expect("write shim");
        std::fs::set_permissions(&fake_git, std::fs::Permissions::from_mode(0o755))
            .expect("chmod shim");

        let mut env = HashMap::new();
        env.insert(
            "PATH".to_string(),
            shim.path().to_string_lossy().to_string(),
        );
        let mut ctx = minicoding_core::tool::ToolContext::new(
            repo.path().to_str().unwrap().into(),
            "t".into(),
        );
        ctx.timeout = std::time::Duration::from_millis(300);
        ctx.env = env;

        let tool = GitApply::new();
        let result = tool
            .execute(
                serde_json::json!({"patch": "--- /dev/null\n+++ b/x.txt\n@@ -0,0 +1 @@\n+a\n"}),
                &ctx,
            )
            .await
            .expect("超时应返回错误结果而非 Err");
        assert!(result.is_error, "超时结果应标记 is_error=true");
        match result.content {
            minicoding_core::model::ToolContent::Text(t) => {
                assert!(t.contains("超时"), "错误文本应说明超时: {t}");
            }
            other => panic!("expected text content, got {other:?}"),
        }
    }

    #[test]
    fn apply_side_effect_is_file_write() {
        let tool = GitApply::new();
        assert_eq!(tool.side_effect(), SideEffect::FileWrite);
    }

    #[test]
    fn apply_schema_has_correct_name() {
        let tool = GitApply::new();
        assert_eq!(tool.name(), "git.apply");
    }

    #[test]
    fn patch_rejects_symlink_vcs_rename_and_windows_drive() {
        assert!(validate_patch_paths("diff --git a/l b/l\nnew file mode 120000\n").is_err());
        assert!(
            validate_patch_paths("rename from src/a.rs\nrename to .git/hooks/pre-commit\n")
                .is_err()
        );
        assert!(
            validate_patch_paths("--- a/C:/Windows/win.ini\n+++ b/C:/Windows/win.ini\n").is_err()
        );
    }

    #[test]
    fn patch_hunk_tracking_allows_markdown_sql_dashes_and_blocks_smuggled_headers() {
        // 合法 unified diff 删除 Markdown/SQL `-- ` 行（渲染为 `--- ...`）与新增 `++ ` 行不应误报
        let legitimate = "\
diff --git a/docs/guide.md b/docs/guide.md
--- a/docs/guide.md
+++ b/docs/guide.md
@@ -1,3 +1,3 @@
 title
--- -- old sql comment / markdown divider
+++ ++ new heading
 footer
";
        let targets = extract_and_validate_patch_targets(legitimate).expect("legitimate hunk");
        assert!(targets.iter().all(|t| t == "docs/guide.md"));

        // 恶意膨胀 hunk 计数后偷渡 diff --git / mode 120000 必须 fail-closed 拦截
        let smuggled = "\
diff --git a/ok.txt b/ok.txt
--- a/ok.txt
+++ b/ok.txt
@@ -1,50 +1,50 @@
-line
diff --git a/../escape.txt b/../escape.txt
--- a/../escape.txt
+++ b/../escape.txt
";
        assert!(extract_and_validate_patch_targets(smuggled).is_err());

        // hunk 旧行数耗尽后的 `--- /etc/passwd` 必须作为文件头拦截
        let exhausted = "\
--- a/ok.txt
+++ b/ok.txt
@@ -1,1 +1,1 @@
-a
+b
--- /etc/passwd
+++ /etc/passwd
";
        assert!(extract_and_validate_patch_targets(exhausted).is_err());
    }
}
