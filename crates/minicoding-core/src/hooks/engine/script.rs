//! `ScriptHook`：把外部可执行命令包装为 `Hook`（见 `docs/hooks.md`）。
//!
//! 协议：`HookInput` JSON → 子进程 stdin；子进程 stdout JSON → `HookOutput`；
//! 退出码 `0`=正常、`2`=deny、其他=错误（见 `protocol.rs`）。
//!
//! # 安全
//!
//! - **凭证隔离（C-04）**：`env_clear()` + 白名单，与 `shell.run` 一致
//! - **资源限制（C-07）**：stdout 截断 1 MiB 防 OOM；超时由 `ScriptHook::timeout`
//!   与 `DispatchConfig::timeout` 双重约束（取较短者）
//! - **路径校验（C-03）**：`modify_input` 仍经 `sandbox_path`，Hook 不能借此越界
//! - **命令注入防护**：`${TOOL_INPUT_<KEY>}` 展开值经 POSIX 单引号转义

use super::protocol;
use minicoding_core::hooks::{Hook, HookError, HookInput, HookMatcher, HookOutput};
use minicoding_core::provider::BoxFuture;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// Hook stdout 字节上限（1 MiB，见 `docs/hooks.md`）。
const MAX_STDOUT_BYTES: usize = 1024 * 1024;

/// 子进程环境变量白名单（复用 core 单一事实来源，跨平台包含 Windows 必备系统变量）。
pub(crate) use minicoding_core::tool::SAFE_ENV_WHITELIST as ENV_WHITELIST;

/// 把外部可执行命令包装为 `Hook`（见 `docs/hooks.md`）。
///
/// 命令模板支持 `${TOOL_INPUT_<KEY>}` 占位符（按工具 input 字段展开，经 shell 转义）。
/// 子进程通过 stdin 收到完整 `HookInput` JSON，stdout 输出 `HookOutput` JSON。
///
/// # 超时
///
/// `ScriptHook::timeout` 是 Hook 自身超时上限；`DispatchConfig::timeout` 是 dispatch
/// 层的全局超时。两者同时生效，取较短者（per-hook 可比全局更短，不可更长）。
///
/// # 安全
///
/// 见模块级文档。
///
/// # 沙箱（C-26）
///
/// 可选注入 `SandboxDriver` + `SandboxPolicy`——启用时 hook 子进程与 `shell.run`
/// 子进程受同等级别的 OS 沙箱约束（landlock/Seatbelt/Job Object）。未注入时
/// 无内核级隔离（legacy 行为）。见 `with_sandbox`。
pub struct ScriptHook {
    name: String,
    matcher: HookMatcher,
    command: String,
    timeout: Duration,
    sandbox_driver: Option<Arc<dyn minicoding_core::sandbox::SandboxDriver>>,
    sandbox_policy: Option<minicoding_core::sandbox::SandboxPolicy>,
}

impl ScriptHook {
    /// 创建 `ScriptHook`。
    ///
    /// # Arguments
    /// * `name` - Hook 唯一名（审计与日志用）。
    /// * `matcher` - 命中哪些事件与工具。
    /// * `command` - 命令模板，支持 `${TOOL_INPUT_<KEY>}` 占位符。
    /// * `timeout` - 单 Hook 超时（与 `DispatchConfig::timeout` 取较短者）。
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        matcher: HookMatcher,
        command: impl Into<String>,
        timeout: Duration,
    ) -> Self {
        Self {
            name: name.into(),
            matcher,
            command: command.into(),
            timeout,
            sandbox_driver: None,
            sandbox_policy: None,
        }
    }

    /// 注入 OS 沙箱（C-26：hook 子进程与 `shell.run` 同等待遇）。
    ///
    /// `apply` 在 spawn 前经 `pre_exec`（Linux/macOS）或 `CREATE_SUSPENDED`
    /// （Windows）约束子进程；未注入时无内核隔离（兼容既有调用方）。
    #[must_use]
    pub fn with_sandbox(
        mut self,
        driver: Arc<dyn minicoding_core::sandbox::SandboxDriver>,
        policy: minicoding_core::sandbox::SandboxPolicy,
    ) -> Self {
        self.sandbox_driver = Some(driver);
        self.sandbox_policy = Some(policy);
        self
    }
}

impl Hook for ScriptHook {
    fn name(&self) -> &str {
        &self.name
    }

    fn matcher(&self) -> &HookMatcher {
        &self.matcher
    }

    fn run(&self, input: HookInput) -> BoxFuture<'_, Result<HookOutput, HookError>> {
        let name = self.name.clone();
        let command = self.command.clone();
        let timeout = self.timeout;
        let sandbox_driver = self.sandbox_driver.clone();
        let sandbox_policy = self.sandbox_policy.clone();
        Box::pin(async move {
            run_script_hook(
                &name,
                &command,
                timeout,
                input,
                sandbox_driver,
                sandbox_policy,
            )
            .await
        })
    }
}

/// 执行 `ScriptHook` 子进程（核心实现）。
/// 为子进程创建新进程组（Unix pgid）。
///
/// 超时时 `kill_on_drop` 只杀直接子进程，子进程启动的孙进程（如 `make`
/// 衍生的编译进程）成为孤儿继续运行。`process_group(0)` 让子进程成为新
/// 进程组 leader（PID=PGID），超时分支 [`kill_process_group`] 杀整个组。
/// 非 Unix 平台跳过（Windows Job Object 已处理进程树）。
#[cfg(unix)]
fn setup_process_group(command: &mut tokio::process::Command) {
    use std::os::unix::process::CommandExt;
    command.as_std_mut().process_group(0);
}
#[cfg(not(unix))]
fn setup_process_group(_command: &mut tokio::process::Command) {}

/// `killpg` 杀整个进程组（含孙进程），避免超时后孤儿进程残留。
#[cfg(unix)]
fn kill_process_group(pid: u32, hook_name: &str) {
    // 严格要求正数 pgid，防止 pid 转换溢出或为 0/-1 误向调用方进程组广播信号。
    let Ok(pgid) = libc::pid_t::try_from(pid) else {
        return;
    };
    if pgid <= 0 {
        return;
    }
    // SAFETY: 进程组由 `setup_process_group` 创建（pgid = 子进程 pid > 0）。
    unsafe {
        libc::killpg(pgid, libc::SIGKILL);
    }
    tracing::debug!(
        hook = %hook_name,
        pid,
        "hook 超时：已 killpg 清理整个进程组（含孙进程）"
    );
}
// 非 Unix 平台无进程组概念，kill_process_group 不在 Windows 上定义
// （调用点位于 #[cfg(unix)] 内，Windows 不编译该分支，不存在死代码）。
// setup_process_group 的 Windows 版本因无条件调用而保留。

///   新增 `post_spawn` 逻辑使函数略超 100 行，线性展开不改分支结构。
#[allow(clippy::too_many_lines)]
async fn run_script_hook(
    name: &str,
    command_template: &str,
    timeout: Duration,
    input: HookInput,
    sandbox_driver: Option<Arc<dyn minicoding_core::sandbox::SandboxDriver>>,
    sandbox_policy: Option<minicoding_core::sandbox::SandboxPolicy>,
) -> Result<HookOutput, HookError> {
    // 1. 展开 ${TOOL_INPUT_<KEY>} 占位符（经 shell 转义防注入）。
    //    Windows 下 cmd.exe 不遵循 POSIX 单引号语义，禁用命令行占位符展开；
    //    脚本统一从 stdin JSON 读取完整上下文。
    #[cfg(windows)]
    let expanded = {
        if command_template.contains("${TOOL_INPUT_") {
            tracing::warn!(
                hook = %name,
                "hook template contains ${{TOOL_INPUT_*}} placeholders; expansion is disabled on Windows (cmd.exe does not honor POSIX quoting). Read input from stdin JSON instead."
            );
        }
        command_template.to_string()
    };
    #[cfg(not(windows))]
    let expanded = expand_placeholders(command_template, &input);

    // 1b. 若 OS 沙箱驱动支持原生隔离启动（如 Win10/11 AppContainer `CreateProcessW`），
    //     优先走驱动原生启动路径，确保 Hook 与 `shell.run` / `git.apply` 享有同等 Tier 2 隔离（C-26）。
    if let (Some(driver), Some(policy)) = (sandbox_driver.as_ref(), sandbox_policy.as_ref()) {
        let mut env_map = std::collections::HashMap::new();
        for env_name in ENV_WHITELIST {
            if let Ok(value) = std::env::var(env_name) {
                env_map.insert((*env_name).to_string(), value);
            }
        }
        let spec = minicoding_core::sandbox::SandboxedCommandSpec {
            program: if cfg!(windows) {
                "cmd.exe".to_string()
            } else {
                "sh".to_string()
            },
            args: if cfg!(windows) {
                vec!["/C".to_string(), expanded.clone()]
            } else {
                vec!["-c".to_string(), expanded.clone()]
            },
            workdir: input.cwd.clone(),
            env: env_map,
            pipe_stdin: true,
        };
        let driver_bg = Arc::clone(driver);
        let policy_bg = policy.clone();
        let maybe_proc =
            tokio::task::spawn_blocking(move || driver_bg.spawn_sandboxed(&policy_bg, &spec))
                .await
                .map_err(|e| {
                    HookError::Internal(format!("sandbox spawn join failed for hook `{name}`: {e}"))
                })?
                .map_err(|e| {
                    HookError::Internal(format!("sandbox spawn failed for hook `{name}`: {e}"))
                })?;
        if let Some(proc) = maybe_proc {
            let json = protocol::encode_input(&input)?;
            return run_sandboxed_script_hook(name, proc, json, timeout).await;
        }
    }

    // 2. 构造子进程命令（Unix: sh -c，Windows: cmd /C）。
    let mut command = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(&expanded);
        c
    } else {
        let mut c = Command::new("sh");
        c.arg("-c").arg(&expanded);
        c
    };

    // 3. cwd 与 env 白名单隔离（C-04）。
    command.current_dir(&input.cwd).env_clear();
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.as_std_mut().creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    for env_name in ENV_WHITELIST {
        if let Ok(value) = std::env::var(env_name) {
            command.env(env_name, value);
        }
    }

    // 3b. OS 沙箱（C-26）：在 stdio 与进程组配置前应用，兼容 bwrap 包装替换 `*cmd`。
    let mut spawn_handle = None;
    if let (Some(driver), Some(policy)) = (sandbox_driver.as_ref(), sandbox_policy.as_ref()) {
        spawn_handle = Some(driver.apply(policy, command.as_std_mut()).map_err(|e| {
            HookError::Internal(format!("sandbox apply failed for hook `{name}`: {e}"))
        })?);
    }

    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    // 注意：绝不在 `driver.apply` 之后再次调用 `creation_flags(...)`，以免覆盖 Windows 沙箱设置的 `CREATE_SUSPENDED`。
    // 新进程组 + 超时 killpg（见 helper）。
    setup_process_group(&mut command);

    // 4. spawn 子进程。
    let mut child = command
        .spawn()
        .map_err(|e| HookError::Internal(format!("spawn hook `{name}` failed: {e}")))?;

    // 4b. post_spawn（Windows Job Object：分配 Job + 恢复线程；其余平台 no-op）
    if let (Some(driver), Some(pid)) = (sandbox_driver.as_ref(), child.id()) {
        let mut handle = spawn_handle.take().unwrap_or_default();
        driver.post_spawn(&mut handle, pid).map_err(|e| {
            let _ = child.start_kill();
            HookError::Internal(format!("sandbox post_spawn failed for hook `{name}`: {e}"))
        })?;
    }

    // 5. 序列化 HookInput JSON，spawn 独立 task 写 stdin（避免与 stdout 读写死锁）。
    //    脚本可选读取 stdin（简单脚本可仅靠命令行参数；完整协议脚本读 stdin 取上下文）。
    let json = protocol::encode_input(&input)?;
    let stdin_handle = child.stdin.take();
    let stdin_task = tokio::spawn(async move {
        if let Some(mut stdin) = stdin_handle {
            // 写入失败（脚本已关闭 stdin）忽略：简单脚本不读 stdin。
            let _ = stdin.write_all(json.as_bytes()).await;
            let _ = stdin.write_all(b"\n").await;
            // stdin drop 关闭管道，脚本读到 EOF。
        }
    });

    // 6. 有界流式读取 stdout/stderr（上限 MAX_STDOUT_BYTES，超限后继续 drain 防 SIGPIPE），
    //    并在统一 timeout 窗口内等待子进程退出。
    let mut stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| HookError::Internal(format!("hook `{name}` stdout pipe missing")))?;
    let mut stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| HookError::Internal(format!("hook `{name}` stderr pipe missing")))?;
    let stdout_task = tokio::spawn(async move {
        minicoding_core::util::read_pipe_capped(&mut stdout_pipe, MAX_STDOUT_BYTES).await
    });
    let stderr_task = tokio::spawn(async move {
        minicoding_core::util::read_pipe_capped(&mut stderr_pipe, MAX_STDOUT_BYTES).await
    });

    #[cfg(unix)]
    let child_pid = child.id();
    let wait_status = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            #[cfg(unix)]
            if let Some(pid) = child_pid {
                kill_process_group(pid, name);
            }
            let _ = child.start_kill();
            stdin_task.abort();
            stdout_task.abort();
            stderr_task.abort();
            return Err(HookError::Internal(format!(
                "hook `{name}` wait failed: {e}"
            )));
        }
        Err(_) => {
            #[cfg(unix)]
            if let Some(pid) = child_pid {
                kill_process_group(pid, name);
            }
            let _ = child.start_kill();
            stdin_task.abort();
            stdout_task.abort();
            stderr_task.abort();
            return Err(HookError::Timeout {
                name: name.to_string(),
                timeout_sec: u32::try_from(timeout.as_secs()).unwrap_or(u32::MAX),
            });
        }
    };

    // 子进程已退出但孙进程可能仍持有 stdin 管道读端：限时 1s 回收，超时强制 abort 防挂起。
    let mut stdin_task = stdin_task;
    if tokio::time::timeout(Duration::from_secs(1), &mut stdin_task)
        .await
        .is_err()
    {
        stdin_task.abort();
    }

    let mut stdout_task = stdout_task;
    let (mut stdout_bytes, stdout_truncated) =
        match tokio::time::timeout(Duration::from_secs(2), &mut stdout_task).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => (Vec::new(), false),
            Err(_) => {
                // 子进程已退出但孙进程仍握住 stdout 写端：Unix 先整组强杀再中止读任务，防孤儿进程残留（C-07）。
                #[cfg(unix)]
                if let Some(pid) = child_pid {
                    kill_process_group(pid, name);
                }
                stdout_task.abort();
                (Vec::new(), false)
            }
        };
    let mut stderr_task = stderr_task;
    let (mut stderr_bytes, stderr_truncated) =
        match tokio::time::timeout(Duration::from_secs(2), &mut stderr_task).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => (Vec::new(), false),
            Err(_) => {
                #[cfg(unix)]
                if let Some(pid) = child_pid {
                    kill_process_group(pid, name);
                }
                stderr_task.abort();
                (Vec::new(), false)
            }
        };

    if stdout_truncated {
        tracing::warn!(
            hook = name,
            max = MAX_STDOUT_BYTES,
            "hook stdout exceeded cap and was truncated"
        );
        let valid = minicoding_core::util::trim_incomplete_utf8_tail_len(&stdout_bytes, true);
        stdout_bytes.truncate(valid);
    }
    if stderr_truncated {
        tracing::warn!(
            hook = name,
            max = MAX_STDOUT_BYTES,
            "hook stderr exceeded cap and was truncated"
        );
        let valid = minicoding_core::util::trim_incomplete_utf8_tail_len(&stderr_bytes, true);
        stderr_bytes.truncate(valid);
    }

    let stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
    // C-04：Hook stderr 会进入 Deny 原因与日志（可能含环境/配置泄露），统一脱敏后再映射退出码。
    let stderr = minicoding_core::policy::redact(&String::from_utf8_lossy(&stderr_bytes));

    // 7. 退出码映射（0=正常解析、2=deny、其他=错误）。
    let code = wait_status.code().unwrap_or(-1);
    protocol::map_exit_code(code, &stdout, &stderr, name)
}

/// 限时回收隔离 Hook 的阻塞管道读取任务；超时触发强杀与 abort，防孙进程握管挂起（C-07）。
async fn drain_sandboxed_hook_pipe(
    task: &mut tokio::task::JoinHandle<(Vec<u8>, bool)>,
    handle: &dyn minicoding_core::sandbox::SandboxedChildHandle,
    hook_name: &str,
    stream_label: &str,
) -> Vec<u8> {
    let (mut bytes, truncated) =
        match tokio::time::timeout(Duration::from_secs(2), &mut *task).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => (Vec::new(), false),
            Err(_) => {
                let _ = handle.kill();
                task.abort();
                (Vec::new(), false)
            }
        };
    if truncated {
        tracing::warn!(
            hook = hook_name,
            stream = stream_label,
            max = MAX_STDOUT_BYTES,
            "sandboxed hook output exceeded cap and was truncated"
        );
        let valid = minicoding_core::util::trim_incomplete_utf8_tail_len(&bytes, true);
        bytes.truncate(valid);
    }
    bytes
}

/// 驱动原生隔离进程（如 Win10/11 `AppContainer`）执行 `ScriptHook`：并发喂入 stdin JSON + 有界流式读写 + 超时强杀。
async fn run_sandboxed_script_hook(
    name: &str,
    mut proc: minicoding_core::sandbox::SandboxedProcess,
    json: String,
    timeout: Duration,
) -> Result<HookOutput, HookError> {
    let stdin_file = proc.stdin.take();
    let stdout_file = proc.stdout.take();
    let stderr_file = proc.stderr.take();
    let handle = Arc::new(proc.handle);

    let mut stdin_task = tokio::task::spawn_blocking(move || {
        if let Some(mut f) = stdin_file {
            use std::io::Write as _;
            let _ = f.write_all(json.as_bytes());
            let _ = f.write_all(b"\n");
        }
    });
    let mut stdout_task = tokio::task::spawn_blocking(move || {
        stdout_file.map_or((Vec::new(), false), |mut f| {
            minicoding_core::util::read_std_pipe_capped(&mut f, MAX_STDOUT_BYTES)
        })
    });
    let mut stderr_task = tokio::task::spawn_blocking(move || {
        stderr_file.map_or((Vec::new(), false), |mut f| {
            minicoding_core::util::read_std_pipe_capped(&mut f, MAX_STDOUT_BYTES)
        })
    });
    let wait_handle = Arc::clone(&handle);
    let mut wait_task = tokio::task::spawn_blocking(move || wait_handle.wait_exit_code());

    let code = match tokio::time::timeout(timeout, &mut wait_task).await {
        Ok(Ok(Ok(c))) => c.unwrap_or(-1),
        wait_err => {
            let _ = handle.kill();
            stdin_task.abort();
            stdout_task.abort();
            stderr_task.abort();
            wait_task.abort();
            return match wait_err {
                Ok(Ok(Err(e))) => Err(HookError::Internal(format!(
                    "sandboxed hook `{name}` wait failed: {e}"
                ))),
                Ok(Err(e)) => Err(HookError::Internal(format!(
                    "sandboxed hook `{name}` wait join failed: {e}"
                ))),
                Err(_) => Err(HookError::Timeout {
                    name: name.to_string(),
                    timeout_sec: u32::try_from(timeout.as_secs()).unwrap_or(u32::MAX),
                }),
                Ok(Ok(Ok(_))) => unreachable!(),
            };
        }
    };

    if tokio::time::timeout(Duration::from_secs(1), &mut stdin_task)
        .await
        .is_err()
    {
        stdin_task.abort();
    }
    let stdout_bytes =
        drain_sandboxed_hook_pipe(&mut stdout_task, handle.as_ref().as_ref(), name, "stdout").await;
    let stderr_bytes =
        drain_sandboxed_hook_pipe(&mut stderr_task, handle.as_ref().as_ref(), name, "stderr").await;
    let stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
    let stderr = minicoding_core::policy::redact(&String::from_utf8_lossy(&stderr_bytes));
    protocol::map_exit_code(code, &stdout, &stderr, name)
}

/// 展开 `${TOOL_INPUT_<KEY>}` 占位符（经 shell 转义防注入）。
///
/// 占位符从 `HookInput::tool.input`（JSON 对象）取键为 `KEY` 的值；
/// 字符串值直接取用，其他类型 JSON 序列化后转义。无对应键时替换为空字符串。
///
/// # 安全
///
/// 所有展开值经 `shell_escape`（POSIX 单引号转义）包裹，防止命令注入。
// 仅非 Windows 平台使用（Windows 禁用占位符展开）。
#[cfg(not(windows))]
fn expand_placeholders(template: &str, input: &HookInput) -> String {
    let tool_input = input
        .tool
        .as_ref()
        .map(|t| &t.input)
        .filter(|v| v.is_object());

    let mut result = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("${TOOL_INPUT_") {
        result.push_str(&rest[..start]);
        let after_start = &rest[start + "${TOOL_INPUT_".len()..];
        if let Some(end) = after_start.find('}') {
            let key = &after_start[..end];
            let value = tool_input
                .and_then(|v| v.get(key))
                .map_or_default(json_value_to_string);
            result.push_str(&shell_escape(&value));
            rest = &after_start[end + 1..];
        } else {
            // 无闭合 `}`，原样保留未完成占位符。
            result.push_str("${TOOL_INPUT_");
            rest = after_start;
        }
    }
    result.push_str(rest);
    result
}

/// 把 JSON 值转为字符串（字符串去引号；其他类型 JSON 序列化）。
// 仅非 Windows 平台使用（Windows 禁用占位符展开）。
#[cfg(not(windows))]
fn json_value_to_string(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Shell 单引号转义（POSIX sh 安全）：`value` → `'value'`，内部 `'` → `'\''`。
///
/// 单引号内除 `'` 外所有字符均无特殊含义，是最安全的转义方式。
// 仅非 Windows 平台使用（Windows 禁用占位符展开）。
#[cfg(not(windows))]
fn shell_escape(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            // 关闭当前单引号、转义单引号、重开单引号。
            escaped.push_str("'\\''");
        } else {
            escaped.push(ch);
        }
    }
    escaped.push('\'');
    escaped
}

#[cfg(test)]
#[path = "script_tests.rs"]
mod tests;
