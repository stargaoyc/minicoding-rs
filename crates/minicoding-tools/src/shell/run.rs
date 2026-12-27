//! `shell.run`：执行 shell 命令（受超时、输出截断、env 过滤、OS 沙箱约束）。
//!
//! M4 接入：spawn 子进程前调 `SandboxDriver::apply` 应用内核级沙箱（第二道防线，
//! C-22）。沙箱策略由 `ToolContext::sandbox_policy` 提供（`Runtime` 注入）。
//! 未注入时退化为无 OS 隔离（兼容 M1-M3 测试）。

use minicoding_core::model::{SideEffect, ToolError, ToolResult, ToolSchema};
use minicoding_core::otel::span_name;
use minicoding_core::provider::BoxFuture;
use minicoding_core::tool::{RenderIntent, Tool, ToolContext};
use serde::Deserialize;
use serde_json::json;
use std::fmt::Write as _;
use std::process::Stdio;
use std::time::Duration;

/// 合并后输出字符上限（C-07 资源不可耗尽；高于 32 KiB 落盘阈值以便 `ToolOutputSpillMiddleware` 完整落盘大日志）。
const MAX_OUTPUT_CHARS: usize = 64_000;

// 子进程 env 白名单（C-04）已上移 `minicoding_core::tool::SAFE_ENV_WHITELIST`
// 单一事实来源。

/// 执行 shell 命令的工具。
pub struct ShellRun {
    schema: ToolSchema,
}

impl ShellRun {
    /// 创建 `shell.run` 工具实例。
    #[must_use]
    pub fn new() -> Self {
        let schema = ToolSchema {
            name: "shell.run".to_string(),
            description:
                "通过 shell 执行命令（Unix 用 sh -c，Windows 用 cmd /C），工作目录为会话工作目录。"
                    .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "要执行的命令。"
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "超时毫秒数（可选，默认由配置决定）。"
                    }
                },
                "required": ["command"]
            }),
        };
        Self { schema }
    }
}

impl Default for ShellRun {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Deserialize)]
struct RunInput {
    command: String,
    timeout_ms: Option<u64>,
}

impl Tool for ShellRun {
    fn name(&self) -> &'static str {
        "shell.run"
    }

    fn schema(&self) -> &ToolSchema {
        &self.schema
    }

    fn side_effect(&self) -> SideEffect {
        SideEffect::Command
    }

    #[allow(clippy::too_many_lines)] // spawn+沙箱+进程组+流式读取的线性执行流
    fn execute(
        &self,
        input: serde_json::Value,
        ctx: &ToolContext,
    ) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
        let workdir = ctx.workdir.clone();
        let default_timeout = ctx.timeout;
        // 沙箱驱动/策略克隆（Option<Arc<...>> / Option<SandboxPolicy>）
        let sandbox_driver = ctx.sandbox_driver.clone();
        let sandbox_policy = ctx.sandbox_policy.clone();
        let canceller = ctx.canceller.clone();
        let max_output_bytes = ctx.max_output_bytes;
        Box::pin(async move {
            let args: RunInput = serde_json::from_value(input)
                .map_err(|e| ToolError::InvalidInput(e.to_string()))?;

            // C-07/：超时默认取 ToolContext（120s）；工具入参只能**缩短**不能超过
            // 上限——防 LLM 传 `timeout_ms: u64::MAX` 使超时约束形同虚设。
            //  `timeout_ms=0` 导致立即超时 kill（schema 允许 minimum 0），
            // 可被 LLM 用作 DoS——钳位到 50ms 最小非零值（CI 修正：1ms 在
            // 慢速 CI（macOS）上连 `echo ok` 的进程创建+管道读取都完不成，
            // 测试偶发失败；50ms 仍远小于任何有效超时，DoS 防护不受影响）。
            let timeout = args
                .timeout_ms
                .map(Duration::from_millis)
                .map_or(default_timeout, |t| t.min(default_timeout))
                .max(Duration::from_millis(50));

            // 若当前 OS 沙箱驱动支持原生隔离启动（如 Win10/11 AppContainer `CreateProcessW`），
            // 直接走驱动原生启动路径并保持完全一致的超时、取消、有界读取与脱敏语义。
            if let (Some(driver), Some(policy)) = (sandbox_driver.as_ref(), sandbox_policy.as_ref())
            {
                let mut env_map = std::collections::HashMap::new();
                for name in minicoding_core::tool::SAFE_ENV_WHITELIST {
                    if let Ok(value) = std::env::var(name) {
                        env_map.insert((*name).to_string(), value);
                    }
                }
                let spec = minicoding_core::sandbox::SandboxedCommandSpec {
                    program: if cfg!(windows) {
                        "cmd.exe".to_string()
                    } else {
                        "sh".to_string()
                    },
                    args: if cfg!(windows) {
                        vec!["/C".to_string(), args.command.clone()]
                    } else {
                        vec!["-c".to_string(), args.command.clone()]
                    },
                    workdir: workdir.clone(),
                    env: env_map,
                    pipe_stdin: false,
                };
                if canceller.is_cancelled() {
                    return Err(ToolError::Cancelled);
                }
                // 驱动原生启动（如 Win10/11 AppContainer Profile/ACL 配置 + CreateProcessW）含同步磁盘/内核调用，
                // 移入 `spawn_blocking` 避免阻塞 Tokio async worker 线程。
                let driver_bg = std::sync::Arc::clone(driver);
                let policy_bg = policy.clone();
                let maybe_proc = tokio::task::spawn_blocking(move || {
                    driver_bg.spawn_sandboxed(&policy_bg, &spec)
                })
                .await
                .map_err(|e| ToolError::Exec(format!("sandbox spawn task join failed: {e}")))?
                .map_err(|e| ToolError::Exec(format!("sandbox spawn failed: {e}")))?;
                if let Some(proc) = maybe_proc {
                    return run_driver_sandboxed_process(
                        proc,
                        timeout,
                        max_output_bytes,
                        canceller,
                    )
                    .await;
                }
            }

            let mut command = super::build_shell_command(&args.command, workdir.as_str());
            // C-04：仅传递白名单 env，凭证变量绝不下传子进程。
            for name in minicoding_core::tool::SAFE_ENV_WHITELIST {
                if let Ok(value) = std::env::var(name) {
                    command.env(name, value);
                }
            }

            // M4：OS 沙箱（第二道防线，C-22）。在 stdio/进程组配置前应用，兼容 bwrap 包装替换 `*cmd`。
            let has_sandbox = sandbox_driver.is_some() && sandbox_policy.is_some();
            let mut spawn_handle = None;
            if let (Some(driver), Some(policy)) = (sandbox_driver.as_ref(), sandbox_policy.as_ref())
            {
                let span = tracing::debug_span!(
                    "sandbox.apply",
                    otel.name = span_name::SANDBOX_APPLY,
                    driver = driver.id(),
                );
                let _enter = span.enter();
                spawn_handle = Some(driver.apply(policy, command.as_std_mut()).map_err(|e| {
                    // 沙箱 apply 失败（如 landlock ruleset 构建失败）视为执行错误，
                    // 由 Runtime 的 denial detector 进一步识别是否为 denial。
                    ToolError::Exec(format!("sandbox apply failed: {e}"))
                })?);
            }

            command
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            // C-07（unix）：通过安全 `process_group(0)` 使子进程自成进程组长（pgid == pid），
            // 在 stdlib 内早于 `pre_exec` 沙箱钩子执行且在 `bwrap` 包装后生效，超时可 `killpg` 整树清理。
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                command.as_std_mut().process_group(0);
            }

            let mut child = command
                .spawn()
                .map_err(|e| ToolError::Exec(format!("failed to spawn command: {e}")))?;

            // Windows Job Object：spawn 后需 post_spawn 分配 Job Object + 恢复线程。
            // Linux/macOS 的 post_spawn 为 no-op（沙箱在 pre_exec 内一次性完成）。
            if has_sandbox
                && let Some(driver) = sandbox_driver.as_ref()
                && let Some(pid) = child.id()
            {
                let mut handle = spawn_handle.take().unwrap_or_default();
                driver.post_spawn(&mut handle, pid).map_err(|e| {
                    // post_spawn 失败（如 Job Object 分配失败）：kill 子进程并报错
                    let _ = child.start_kill();
                    ToolError::Exec(format!("sandbox post_spawn failed: {e}"))
                })?;
            }

            // C-07：流式读取 + 每路字节上限——不再 `wait_with_output` 全量缓冲
            // （超时窗口内 `cat /dev/urandom` 可打爆内存）。上限取 ToolContext 的
            // max_output_bytes（默认 1 MiB），显示层仍有 MAX_OUTPUT_CHARS 二次截断。
            let cap = max_output_bytes;
            let mut stdout_pipe = child
                .stdout
                .take()
                .ok_or_else(|| ToolError::Exec("stdout 管道丢失".into()))?;
            let mut stderr_pipe = child
                .stderr
                .take()
                .ok_or_else(|| ToolError::Exec("stderr 管道丢失".into()))?;
            let stdout_task = tokio::spawn(async move { read_capped(&mut stdout_pipe, cap).await });
            let stderr_task = tokio::spawn(async move { read_capped(&mut stderr_pipe, cap).await });
            //  `Child::id()` 在 `wait()` 完成后返回 None——须在 wait 前
            // 捕获 pid，供 killpg 清理后台持管孙进程（见 `kill_process_tree`）。
            let child_pid = child.id();

            // 同时监听超时与协作式取消，均先 killpg 整树再 start_kill 兜底。
            let status = tokio::select! {
                () = canceller.cancelled() => {
                    kill_process_tree(child_pid).await;
                    let _ = child.start_kill();
                    stdout_task.abort();
                    stderr_task.abort();
                    return Err(ToolError::Cancelled);
                }
                waited = tokio::time::timeout(timeout, child.wait()) => {
                    if let Ok(r) = waited {
                        r.map_err(ToolError::Io)?
                    } else {
                        kill_process_tree(child_pid).await;
                        let _ = child.start_kill();
                        let _ = drain_pipes(stdout_task, child_pid).await;
                        let _ = drain_pipes(stderr_task, child_pid).await;
                        return Err(ToolError::Timeout(timeout));
                    }
                }
            };
            //   子进程已退出，但后台孙进程（如 `setsid sleep &`）
            // 可能仍持管道写端致 `read` 永不 EOF（C-07 永久挂起）。宽限排空 +
            // 超时强杀兜底后收割已读部分。
            let out_bytes = drain_pipes(stdout_task, child_pid).await;
            let err_bytes = drain_pipes(stderr_task, child_pid).await;

            let status_code = status.code();
            Ok(finalize_shell_output(
                &out_bytes,
                &err_bytes,
                cap,
                status_code,
            ))
        })
    }

    /// 渲染意图：命令输出 → 代码片段（语言未知，可能是 shell 输出或日志）。
    fn render_output(&self, result: &ToolResult) -> RenderIntent {
        match &result.content {
            minicoding_core::model::ToolContent::Text(text) => RenderIntent::Code {
                lang: None,
                content: text.clone(),
            },
            _ => RenderIntent::default_for(result),
        }
    }
}

/// 统一消费驱动原生启动的隔离进程（如 Win10/11 `AppContainer`）：有界读取 + 超时/取消强杀 + 统一脱敏。
async fn run_driver_sandboxed_process(
    mut proc: minicoding_core::sandbox::SandboxedProcess,
    timeout: Duration,
    cap: usize,
    canceller: minicoding_core::tool::CancellationToken,
) -> Result<ToolResult, ToolError> {
    let stdout_file = proc.stdout.take();
    let stderr_file = proc.stderr.take();
    let handle = std::sync::Arc::new(proc.handle);

    let out_task = tokio::task::spawn_blocking(move || read_std_capped(stdout_file, cap));
    let err_task = tokio::task::spawn_blocking(move || read_std_capped(stderr_file, cap));

    let wait_handle = std::sync::Arc::clone(&handle);
    let mut wait_task = tokio::task::spawn_blocking(move || wait_handle.wait_exit_code());

    let exit_code = tokio::select! {
        () = canceller.cancelled() => {
            let _ = handle.kill();
            out_task.abort();
            err_task.abort();
            wait_task.abort();
            return Err(ToolError::Cancelled);
        }
        waited = tokio::time::timeout(timeout, &mut wait_task) => {
            match waited {
                Ok(Ok(Ok(code))) => code,
                Ok(Ok(Err(e))) => {
                    let _ = handle.kill();
                    out_task.abort();
                    err_task.abort();
                    return Err(ToolError::Exec(format!("sandbox wait failed: {e}")));
                }
                Ok(Err(e)) => {
                    let _ = handle.kill();
                    out_task.abort();
                    err_task.abort();
                    return Err(ToolError::Exec(format!("sandbox wait join error: {e}")));
                }
                Err(_) => {
                    let _ = handle.kill();
                    out_task.abort();
                    err_task.abort();
                    return Err(ToolError::Timeout(timeout));
                }
            }
        }
    };

    let out_bytes = tokio::time::timeout(PIPE_DRAIN_GRACE, out_task)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    let err_bytes = tokio::time::timeout(PIPE_DRAIN_GRACE, err_task)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();

    Ok(finalize_shell_output(
        &out_bytes, &err_bytes, cap, exit_code,
    ))
}

fn read_std_capped(file: Option<std::fs::File>, cap: usize) -> Vec<u8> {
    use std::io::Read as _;
    let Some(mut f) = file else {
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

fn finalize_shell_output(
    out_bytes: &[u8],
    err_bytes: &[u8],
    cap: usize,
    exit_code: Option<i32>,
) -> ToolResult {
    let out_slice = if out_bytes.len() >= cap {
        &out_bytes[..trim_incomplete_utf8_tail(out_bytes)]
    } else {
        out_bytes
    };
    let err_slice = if err_bytes.len() >= cap {
        &err_bytes[..trim_incomplete_utf8_tail(err_bytes)]
    } else {
        err_bytes
    };
    let stdout = String::from_utf8_lossy(out_slice).into_owned();
    let stderr = String::from_utf8_lossy(err_slice).into_owned();
    let mut combined = stdout;
    if !stderr.is_empty() {
        if !combined.is_empty() {
            combined.push_str("\n--- stderr ---\n");
        }
        combined.push_str(&stderr);
    }

    // 统一经 minicoding_core::policy::redact 脱敏（C-04 单一事实源）。
    let combined = minicoding_core::policy::redact(&combined);

    let stream_truncated = out_bytes.len() >= cap || err_bytes.len() >= cap;
    let (text, truncated) = {
        let (t, tr) = truncate_chars(combined, MAX_OUTPUT_CHARS);
        (t, tr || stream_truncated)
    };

    let mut result_text = String::new();
    match exit_code {
        Some(0) => {}
        Some(code) => {
            let _ = writeln!(result_text, "[exit code: {code}]");
        }
        None => result_text.push_str("[terminated by signal]\n"),
    }
    result_text.push_str(&text);

    let bytes = result_text.len();
    let is_error = exit_code != Some(0);
    let mut result = if is_error {
        ToolResult::err_text(result_text)
    } else {
        ToolResult::ok_text(result_text)
    };
    result.metadata.truncated = truncated;
    result.metadata.bytes = bytes;
    result
}

/// 当字节读取触达 `cap` 上限时，剥离末尾被切半的多字节 UTF-8 序列（1..=3 字节），避免输出尾出现 `U+FFFD`。
fn trim_incomplete_utf8_tail(bytes: &[u8]) -> usize {
    for back in 1..=3.min(bytes.len()) {
        let start = bytes.len() - back;
        let lead = bytes[start];
        let expected = if lead & 0xE0 == 0xC0 {
            2
        } else if lead & 0xF0 == 0xE0 {
            3
        } else if lead & 0xF8 == 0xF0 {
            4
        } else {
            continue;
        };
        if back < expected && bytes[start + 1..].iter().all(|&b| (b & 0xC0) == 0x80) {
            return start;
        }
    }
    bytes.len()
}

/// 按字符数执行头尾保留（Head+Tail）截断，超出则省略中间段并附加截断标记（C-07）。
///
/// 保留前 40%（命令启动上下文）与后 60%（编译器报错、测试失败摘要与栈回溯），
/// 避免仅保留头部导致关键诊断尾部被裁掉。返回 `(截断后的文本, 是否发生了截断)`。
#[must_use]
fn truncate_chars(text: String, max_chars: usize) -> (String, bool) {
    let total_chars = text.chars().count();
    if total_chars <= max_chars {
        return (text, false);
    }
    let indicator = "\n... [output truncated] ...\n";
    let ind_chars = indicator.chars().count();
    if max_chars <= ind_chars {
        let truncated: String = text.chars().take(max_chars).collect();
        return (truncated, true);
    }
    let budget = max_chars - ind_chars;
    let head_chars = budget * 2 / 5;
    let tail_chars = budget - head_chars;

    let head: String = text.chars().take(head_chars).collect();
    let tail: String = text
        .chars()
        .skip(total_chars.saturating_sub(tail_chars))
        .collect();
    let mut result = String::with_capacity(head.len() + indicator.len() + tail.len());
    result.push_str(&head);
    result.push_str(indicator);
    result.push_str(&tail);
    (result, true)
}

/// 带字节上限的异步读取——达到上限后继续消费管道（防 SIGPIPE 干扰子进程）
/// 但不再累积内存，返回实际保留的字节。
async fn read_capped<R: tokio::io::AsyncRead + Unpin>(r: &mut R, cap: usize) -> std::vec::Vec<u8> {
    use tokio::io::AsyncReadExt;
    let mut buf = Vec::with_capacity(cap.min(64 * 1024));
    let mut chunk = [0u8; 8192];
    loop {
        match r.read(&mut chunk).await {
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

/// 子进程退出后管道排空宽限（修复）。
///
/// 后台孙进程（如 `sh -c 'setsid sleep 100 & echo done'`）可持管道写端不关，
/// `read` 永不 EOF——无宽限则 `drain_pipes` 永久挂起（C-07 资源不可耗尽）。
/// 正常命令管道随子进程退出立即 EOF，本宽限不增加常规延迟。
const PIPE_DRAIN_GRACE: Duration = Duration::from_secs(3);

/// 收割管道读取任务：先给 [`PIPE_DRAIN_GRACE`] 排空；超时（后台进程持管）
/// 则 killpg 整树强杀强制关闭写端，再等待任务返回已读部分。
async fn drain_pipes(
    mut task: tokio::task::JoinHandle<std::vec::Vec<u8>>,
    child_pid: Option<u32>,
) -> std::vec::Vec<u8> {
    match tokio::time::timeout(PIPE_DRAIN_GRACE, &mut task).await {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(_)) => Vec::new(),
        Err(_) => {
            kill_process_tree(child_pid).await;
            if let Ok(Ok(bytes)) = tokio::time::timeout(Duration::from_secs(2), &mut task).await {
                bytes
            } else {
                task.abort();
                Vec::new()
            }
        }
    }
}

/// Unix：killpg 整树强杀——子进程 spawn 前经 `setpgid(0,0)` 自成组长，
/// `pgid == pid`，向整组发 SIGKILL 可清理后台孙进程。
#[cfg(unix)]
async fn kill_process_tree(child_pid: Option<u32>) {
    if let Some(pid) = child_pid {
        // SAFETY: killpg 仅向进程组发信号，不触碰子进程内存；pgid==pid
        // 由 pre_exec 内 setpgid(0,0) 保证；pid 来自 tokio Child（存在性已验证）。
        let _ = tokio::task::spawn_blocking(move || unsafe {
            libc::killpg(i32::try_from(pid).unwrap_or(-1), libc::SIGKILL)
        })
        .await;
    }
}

/// Windows：无 killpg 语义；由 Job Object `KILL_ON_JOB_CLOSE` 与
/// `kill_on_drop`/`start_kill` 兜底（文档化残余：孙进程清理异步）。
#[cfg(not(unix))]
#[allow(clippy::unused_async)]
async fn kill_process_tree(_child_pid: Option<u32>) {}

#[cfg(test)]
#[path = "run_tests.rs"]
mod tests;
