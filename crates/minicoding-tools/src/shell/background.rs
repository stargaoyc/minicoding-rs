//! `shell.background`：异步 spawn 命令，立即返回 `shell_id`。
//!
//! 与 `shell.run` 共享命令构造逻辑，但不等待完成——stdout/stderr 由后台 task
//! 持续累积到缓冲区，供 [`super::output::ShellOutput`] 非阻塞读取。
//!
//! ## 存储抽象
//!
//! [`BackgroundShellStore`] 抽象后台 shell 生命周期（与 `TaskStore` 同构）。
//! 默认实现 [`InMemoryBackgroundShellStore`] 持有 `tokio::sync::Mutex<HashMap>`；
//! Runtime 可注入自定义实现（如跨会话持久化）。
//!
//! ## 条目回收
//!
//! store 此前只增不减：长会话中每次 `shell.background` 都累积一条
//! `ShellEntry`（含输出缓冲 Arc），永不回收导致内存缓慢泄漏。现设
//! [`MAX_TRACKED_SHELLS`] 硬上限（128 条）：注册新条目前若已达上限，淘汰
//! **最旧的已完成**条目；若无已完成条目则淘汰全局最旧——保证上限硬约束成立。
//! 被淘汰条目的 `shell_id` 随即失效（`shell.output`/`kill` 返回 `NotFound`）；
//! 运行中进程经 `kill_on_drop` 终止，不会残留孤儿进程。

use minicoding_core::metrics;
use minicoding_core::model::{SideEffect, ToolError, ToolResult, ToolSchema};
use minicoding_core::otel::span_name;
use minicoding_core::provider::BoxFuture;
use minicoding_core::tool::{RenderIntent, Tool};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::io::AsyncReadExt;
use tokio::sync::Mutex;

/// 后台 shell 存储条目上限：超出后淘汰最旧条目。
const MAX_TRACKED_SHELLS: usize = 128;

/// 后台 shell 的当前状态快照（非阻塞读取）。
#[derive(Debug, Clone)]
pub struct BackgroundShellStatus {
    /// 已累积的 stdout（截止读取时刻）。
    pub stdout: String,
    /// 已累积的 stderr（截止读取时刻）。
    pub stderr: String,
    /// 进程是否已退出。
    pub exited: bool,
    /// 退出码（`exited == true` 时为 `Some(code)`）。
    pub exit_code: Option<i32>,
}

/// 后台 shell 存储抽象（`dyn` 兼容，方法返回 `BoxFuture`）。
///
/// 三个 shell 后台工具（`shell.background`/`output`/`kill`）共享同一个 store
/// 实例（`Arc<dyn BackgroundShellStore>`），通过 `shell_id` 索引。
/// 沙箱注入参数（`shell.run` 同款：spawn 前 `apply`，spawn 后 `post_spawn`）。
pub struct SpawnSandbox {
    pub driver: std::sync::Arc<dyn minicoding_core::sandbox::SandboxDriver>,
    pub policy: minicoding_core::sandbox::SandboxPolicy,
}

pub trait BackgroundShellStore: Send + Sync {
    /// Spawn 命令到后台，返回 `shell_id`。`max_output_bytes` 为每路输出缓冲上限。
    fn spawn(
        &self,
        command: String,
        workdir: String,
        env: HashMap<String, String>,
        sandbox: Option<SpawnSandbox>,
        max_output_bytes: usize,
    ) -> BoxFuture<'_, Result<String, ToolError>>;
    /// 非阻塞读取已累积的输出 + 退出状态。
    fn output(&self, shell_id: String) -> BoxFuture<'_, Result<BackgroundShellStatus, ToolError>>;
    /// 终止后台 shell；若已退出则无操作。
    fn kill(&self, shell_id: String) -> BoxFuture<'_, Result<(), ToolError>>;
}

/// 单个后台 shell 条目（缓冲区 + 退出码 + 零轮询终止信号通道）。
///
/// 后台 wait task 独占 `Child` 并在 `tokio::select!` 中事件驱动等待 `child.wait()` 或 `kill_tx` 信号，
/// 彻底消除 `try_wait` 定时轮询与尾延迟；`kill` / 淘汰发送 oneshot 信号立即触发 `killpg`/`start_kill`。
struct ShellEntry {
    stdout: Arc<Mutex<String>>,
    stderr: Arc<Mutex<String>>,
    exit_code: Arc<Mutex<Option<i32>>>,
    kill_tx: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    /// 插入序号（单调递增，淘汰"最旧"条目的依据）。
    seq: u64,
}

/// 内存后台 shell 存储（默认实现，非持久化）。
///
/// 使用 `tokio::sync::Mutex`（见 AGENTS.md §2.4）；`output`/`kill` 临界区内无
/// `await`（仅 clone/kill）。后台读取 task 持有 `Arc<Mutex<String>>` 缓冲区，
/// 与 store 无锁竞争。条目数受 `MAX_TRACKED_SHELLS` 约束（见模块文档）。
pub struct InMemoryBackgroundShellStore {
    shells: Mutex<HashMap<String, ShellEntry>>,
    /// 插入序号发生器（与 `shells` 锁解耦，仅 `fetch_add`）。
    next_seq: AtomicU64,
}

impl Default for InMemoryBackgroundShellStore {
    fn default() -> Self {
        Self {
            shells: Mutex::new(HashMap::new()),
            next_seq: AtomicU64::new(0),
        }
    }
}

impl InMemoryBackgroundShellStore {
    /// 创建空存储。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 将驱动原生隔离进程（如 Win10/11 `AppContainer`）注册为受管后台 shell 条目。
    async fn register_sandboxed_process(
        &self,
        mut proc: minicoding_core::sandbox::SandboxedProcess,
        max_output_bytes: usize,
    ) -> String {
        let shell_id = ulid::Ulid::new().to_string();
        let stdout_buf: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        let stderr_buf: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        let exit_code: Arc<Mutex<Option<i32>>> = Arc::new(Mutex::new(None));
        let (kill_tx, kill_rx) = tokio::sync::oneshot::channel::<()>();

        if let Some(stdout) = proc.stdout.take() {
            let buf_clone = Arc::clone(&stdout_buf);
            tokio::spawn(async move {
                read_capped_to_buffer(
                    tokio::fs::File::from_std(stdout),
                    buf_clone,
                    max_output_bytes,
                )
                .await;
            });
        }
        if let Some(stderr) = proc.stderr.take() {
            let buf_clone = Arc::clone(&stderr_buf);
            tokio::spawn(async move {
                read_capped_to_buffer(
                    tokio::fs::File::from_std(stderr),
                    buf_clone,
                    max_output_bytes,
                )
                .await;
            });
        }

        let exit_code_clone = Arc::clone(&exit_code);
        let handle = Arc::new(proc.handle);
        tokio::spawn(async move {
            let wait_handle = Arc::clone(&handle);
            let mut wait_task = tokio::task::spawn_blocking(move || wait_handle.wait_exit_code());
            let code = tokio::select! {
                wait_res = &mut wait_task => {
                    match wait_res {
                        Ok(Ok(Some(c))) => c,
                        _ => -1,
                    }
                }
                _ = kill_rx => {
                    let _ = handle.kill();
                    if let Ok(Ok(Ok(Some(c)))) = tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        &mut wait_task,
                    )
                    .await
                    {
                        c
                    } else {
                        wait_task.abort();
                        -1
                    }
                }
            };
            *exit_code_clone.lock().await = Some(code);
        });

        let entry = ShellEntry {
            stdout: stdout_buf,
            stderr: stderr_buf,
            exit_code,
            kill_tx: std::sync::Mutex::new(Some(kill_tx)),
            seq: self.next_seq.fetch_add(1, Ordering::Relaxed),
        };
        let mut shells = self.shells.lock().await;
        evict_oldest(&mut shells);
        shells.insert(shell_id.clone(), entry);
        metrics::set_background_shells(shells.len() as u64);
        shell_id
    }
}

impl BackgroundShellStore for InMemoryBackgroundShellStore {
    #[tracing::instrument(skip(self, sandbox), fields(otel.name = span_name::SHELL_BG_SPAWN))]
    fn spawn(
        &self,
        command: String,
        workdir: String,
        env: HashMap<String, String>,
        sandbox: Option<SpawnSandbox>,
        max_output_bytes: usize,
    ) -> BoxFuture<'_, Result<String, ToolError>> {
        Box::pin(async move {
            // 0. 若当前 OS 沙箱驱动支持原生隔离启动（如 Win10/11 AppContainer `CreateProcessW`），
            //    直接走驱动原生启动路径，使 `shell.background` 与 `shell.run` / `git.apply` 享有同等 Tier 2 隔离。
            if let Some(sb) = sandbox.as_ref() {
                let spec = minicoding_core::sandbox::SandboxedCommandSpec {
                    program: if cfg!(windows) {
                        "cmd.exe".to_string()
                    } else {
                        "sh".to_string()
                    },
                    args: if cfg!(windows) {
                        vec!["/C".to_string(), command.clone()]
                    } else {
                        vec!["-c".to_string(), command.clone()]
                    },
                    workdir: camino::Utf8PathBuf::from(&workdir),
                    env: env.clone(),
                    pipe_stdin: false,
                };
                let driver_bg = Arc::clone(&sb.driver);
                let policy_bg = sb.policy.clone();
                let maybe_proc = tokio::task::spawn_blocking(move || {
                    driver_bg.spawn_sandboxed(&policy_bg, &spec)
                })
                .await
                .map_err(|e| ToolError::Exec(format!("sandbox spawn join failed: {e}")))?
                .map_err(|e| ToolError::Exec(format!("sandbox spawn failed: {e}")))?;
                if let Some(proc) = maybe_proc {
                    return Ok(self
                        .register_sandboxed_process(proc, max_output_bytes)
                        .await);
                }
            }

            // 1. 构造命令（复用 shell::build_shell_command：Unix `sh -c`，Windows `cmd /C`，清空继承 env）
            let mut cmd = super::build_shell_command(&command, &workdir);
            cmd.envs(env);

            // C-22 对齐：在配置 stdio/进程组前应用 OS 沙箱，兼容 bwrap 包装替换 `*cmd`。
            let has_sandbox = sandbox.as_ref().is_some();
            let mut spawn_handle = None;
            if let Some(sb) = sandbox.as_ref() {
                let span = tracing::debug_span!(
                    "sandbox.apply",
                    otel.name = span_name::SANDBOX_APPLY,
                    driver = sb.driver.id(),
                );
                let _enter = span.enter();
                spawn_handle = Some(
                    sb.driver
                        .apply(&sb.policy, cmd.as_std_mut())
                        .map_err(|e| ToolError::Exec(format!("sandbox apply failed: {e}")))?,
                );
            }

            // Detach stdin so interactive commands fail fast instead of hanging or consuming host input.
            cmd.stdin(std::process::Stdio::null());
            cmd.stdout(std::process::Stdio::piped());
            cmd.stderr(std::process::Stdio::piped());
            cmd.kill_on_drop(true);

            // Place background process in its own process group (runs before pre_exec sandbox hooks, safe).
            #[cfg(unix)]
            {
                use std::os::unix::process::CommandExt;
                cmd.as_std_mut().process_group(0);
            }

            // 2. Spawn 子进程
            let mut child = cmd
                .spawn()
                .map_err(|e| ToolError::Exec(format!("spawn 失败: {e}")))?;

            // Windows Job Object post_spawn（与 run.rs 一致；Linux/macOS no-op）
            if has_sandbox
                && let Some(sb) = sandbox.as_ref()
                && let Some(pid) = child.id()
            {
                let mut handle = spawn_handle.take().unwrap_or_default();
                sb.driver.post_spawn(&mut handle, pid).map_err(|e| {
                    let _ = child.start_kill();
                    ToolError::Exec(format!("sandbox post_spawn failed: {e}"))
                })?;
            }

            // 3. 取出 stdout/stderr handle（spawn 后 piped 必有）
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| ToolError::Exec("stdout pipe 丢失".into()))?;
            let stderr = child
                .stderr
                .take()
                .ok_or_else(|| ToolError::Exec("stderr pipe 丢失".into()))?;

            // 4. 生成 shell_id（ULID，与 task_id 一致策略）
            let shell_id = ulid::Ulid::new().to_string();

            // 5. 共享缓冲区 + 退出码 + oneshot 终止信号通道
            let stdout_buf: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
            let stderr_buf: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
            let exit_code: Arc<Mutex<Option<i32>>> = Arc::new(Mutex::new(None));
            let (kill_tx, kill_rx) = tokio::sync::oneshot::channel::<()>();

            // 6. 后台 task：持续读 stdout/stderr → 追加缓冲区（带字节上限）
            let stdout_buf_clone = Arc::clone(&stdout_buf);
            tokio::spawn(async move {
                read_capped_to_buffer(stdout, stdout_buf_clone, max_output_bytes).await;
            });
            let stderr_buf_clone = Arc::clone(&stderr_buf);
            tokio::spawn(async move {
                read_capped_to_buffer(stderr, stderr_buf_clone, max_output_bytes).await;
            });

            // 7. 后台 task：零轮询事件驱动等待子进程退出或 kill 信号（`tokio::select!`）。
            let exit_code_clone = Arc::clone(&exit_code);
            tokio::spawn(async move {
                let mut child = child;
                let code = tokio::select! {
                    wait_res = child.wait() => {
                        match wait_res {
                            Ok(status) => status.code().unwrap_or(-1),
                            Err(_) => -1,
                        }
                    }
                    _ = kill_rx => {
                        #[cfg(unix)]
                        if let Some(pid) = child.id() {
                            let _ = tokio::task::spawn_blocking(move || unsafe {
                                libc::killpg(i32::try_from(pid).unwrap_or(-1), libc::SIGKILL)
                            })
                            .await;
                        }
                        let _ = child.start_kill();
                        match child.wait().await {
                            Ok(status) => status.code().unwrap_or(-1),
                            Err(_) => -1,
                        }
                    }
                };
                *exit_code_clone.lock().await = Some(code);
            });

            // 8. 注册到 store：已达上限先淘汰最旧条目（
            //    策略见 `evict_oldest` 与模块文档）
            let entry = ShellEntry {
                stdout: stdout_buf,
                stderr: stderr_buf,
                exit_code,
                kill_tx: std::sync::Mutex::new(Some(kill_tx)),
                seq: self.next_seq.fetch_add(1, Ordering::Relaxed),
            };
            let mut shells = self.shells.lock().await;
            evict_oldest(&mut shells);
            shells.insert(shell_id.clone(), entry);
            // Metrics：后台 shell 数 gauge
            metrics::set_background_shells(shells.len() as u64);

            Ok(shell_id)
        })
    }

    #[tracing::instrument(skip(self), fields(otel.name = "shell.bg_output"))]
    fn output(&self, shell_id: String) -> BoxFuture<'_, Result<BackgroundShellStatus, ToolError>> {
        Box::pin(async move {
            let stdout;
            let stderr;
            let exit_code;
            {
                let shells = self.shells.lock().await;
                let entry = shells
                    .get(&shell_id)
                    .ok_or_else(|| ToolError::NotFound(shell_id.clone()))?;
                stdout = entry.stdout.lock().await.clone();
                stderr = entry.stderr.lock().await.clone();
                exit_code = *entry.exit_code.lock().await;
            }
            Ok(BackgroundShellStatus {
                stdout,
                stderr,
                exited: exit_code.is_some(),
                exit_code,
            })
        })
    }

    fn kill(&self, shell_id: String) -> BoxFuture<'_, Result<(), ToolError>> {
        Box::pin(async move {
            let shells = self.shells.lock().await;
            let entry = shells.get(&shell_id).ok_or(ToolError::NotFound(shell_id))?;
            let exit_code = *entry.exit_code.lock().await;
            if exit_code.is_some() {
                return Ok(()); // 已退出，幂等
            }
            if let Some(tx) = entry
                .kill_tx
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                let _ = tx.send(());
            }
            Ok(())
        })
    }
}

/// 淘汰最旧条目使 store 不超过 `MAX_TRACKED_SHELLS`。
///
/// 优先淘汰最旧的已完成条目；若全部仍在运行则淘汰全局最旧条目并主动终止其进程组，
/// 防止被淘汰条目演变为孤儿进程。
fn evict_oldest(shells: &mut HashMap<String, ShellEntry>) {
    if shells.len() < MAX_TRACKED_SHELLS {
        return;
    }
    let victim = shells
        .iter()
        .min_by_key(|(_, e)| {
            let completed = e.exit_code.try_lock().is_ok_and(|g| g.is_some());
            (u8::from(!completed), e.seq)
        })
        .map(|(id, _)| id.clone());
    if let Some(id) = victim {
        if let Some(entry) = shells.get(&id) {
            let running = entry.exit_code.try_lock().is_ok_and(|g| g.is_none());
            if running
                && let Some(tx) = entry
                    .kill_tx
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take()
            {
                let _ = tx.send(());
                tracing::warn!(shell_id = %id, "后台 shell 条目达上限且仍在运行：已发送终止信号");
            }
        }
        shells.remove(&id);
        tracing::debug!(shell_id = %id, "后台 shell 条目已达上限，淘汰最旧条目");
    }
}

/// 持续读取 `AsyncRead` 到共享缓冲区，跨 chunk 保留末尾不完整 UTF-8 字节序列（避免中文/Emoji 跨 4 KiB 边界产生 U+FFFD 乱码），
/// 超过 `cap` 字节后追加一次性截断标记，并继续排空管道至 EOF 以避免长驻子进程因管道写端阻塞或 SIGPIPE 异常退出。
async fn read_capped_to_buffer<R: tokio::io::AsyncRead + Unpin>(
    mut reader: R,
    buf: Arc<Mutex<String>>,
    cap: usize,
) {
    let mut chunk = [0u8; 4096];
    let mut pending_utf8: Vec<u8> = Vec::with_capacity(4);
    let mut total = 0usize;
    let mut marked = false;
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => {
                if !pending_utf8.is_empty() && !marked {
                    let tail = String::from_utf8_lossy(&pending_utf8);
                    buf.lock().await.push_str(&tail);
                    pending_utf8.clear();
                }
                break;
            }
            Ok(n) => {
                if marked {
                    continue;
                }
                let remain = cap.saturating_sub(total);
                let take = n.min(remain);
                if take > 0 {
                    total = total.saturating_add(take);
                    let mut combined = Vec::with_capacity(pending_utf8.len() + take);
                    combined.extend_from_slice(&pending_utf8);
                    combined.extend_from_slice(&chunk[..take]);
                    pending_utf8.clear();

                    let mut decoded = String::new();
                    let mut slice = combined.as_slice();
                    loop {
                        match std::str::from_utf8(slice) {
                            Ok(valid) => {
                                decoded.push_str(valid);
                                break;
                            }
                            Err(e) => {
                                let valid_up_to = e.valid_up_to();
                                if valid_up_to > 0
                                    && let Ok(prefix) = std::str::from_utf8(&slice[..valid_up_to])
                                {
                                    decoded.push_str(prefix);
                                }
                                if let Some(err_len) = e.error_len() {
                                    decoded.push('\u{FFFD}');
                                    slice = &slice[valid_up_to + err_len..];
                                } else {
                                    // 末尾是不完整的多字节 UTF-8 前缀，暂存待下一个 chunk 拼接
                                    pending_utf8.extend_from_slice(&slice[valid_up_to..]);
                                    break;
                                }
                            }
                        }
                    }
                    if !decoded.is_empty() {
                        buf.lock().await.push_str(&decoded);
                    }
                }
                if take < n {
                    if !pending_utf8.is_empty() {
                        let tail = String::from_utf8_lossy(&pending_utf8);
                        buf.lock().await.push_str(&tail);
                        pending_utf8.clear();
                    }
                    marked = true;
                    buf.lock()
                        .await
                        .push_str("\n...[output truncated: 超过后台输出上限，进程继续运行]");
                }
            }
        }
    }
}

/// `shell.background` 工具：异步 spawn 命令，返回 `shell_id`。
pub struct ShellBackground {
    schema: ToolSchema,
    store: Arc<dyn BackgroundShellStore>,
}

impl ShellBackground {
    /// 创建工具实例，注入共享 [`BackgroundShellStore`]。
    #[must_use]
    pub fn new(store: Arc<dyn BackgroundShellStore>) -> Self {
        let schema = ToolSchema {
            name: "shell.background".into(),
            description: "在后台异步执行 shell 命令，立即返回 shell_id。\
                          用 shell.output 非阻塞读取输出，shell.kill 终止。"
                .into(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "要执行的 shell 命令（Unix 用 sh -c 语义，Windows 用 cmd /C 语义）"
                    }
                },
                "required": ["command"]
            }),
        };
        Self { schema, store }
    }
}

impl Tool for ShellBackground {
    fn name(&self) -> &str {
        &self.schema.name
    }
    fn schema(&self) -> &ToolSchema {
        &self.schema
    }
    fn side_effect(&self) -> SideEffect {
        SideEffect::Command
    }

    fn execute(
        &self,
        params: serde_json::Value,
        ctx: &minicoding_core::tool::ToolContext,
    ) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
        let store = Arc::clone(&self.store);
        let workdir = ctx.workdir.to_string();
        let env = ctx.env.clone();
        let sandbox = match (ctx.sandbox_driver.clone(), ctx.sandbox_policy.clone()) {
            (Some(driver), Some(policy)) => Some(SpawnSandbox { driver, policy }),
            _ => None,
        };
        let max_output_bytes = ctx.max_output_bytes;
        Box::pin(async move {
            let command: String = params
                .get("command")
                .and_then(|v| v.as_str())
                .ok_or_else(|| ToolError::InvalidInput("command 缺失".into()))?
                .to_string();
            let shell_id = store
                .spawn(command, workdir, env, sandbox, max_output_bytes)
                .await?;
            Ok(ToolResult::ok_text(format!(
                "后台 shell 已启动 (shell_id={shell_id})。用 shell.output 读取输出。"
            )))
        })
    }

    /// 渲染意图：启动确认消息，文本直出。
    fn render_output(&self, result: &ToolResult) -> RenderIntent {
        RenderIntent::default_for(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn test_workdir() -> String {
        std::env::temp_dir().to_string_lossy().into_owned()
    }

    fn test_env() -> HashMap<String, String> {
        minicoding_core::tool::sanitized_env()
    }

    #[tokio::test]
    async fn store_spawn_and_output_basic() {
        let store = InMemoryBackgroundShellStore::new();
        let env = test_env();

        let shell_id = store
            .spawn(
                "echo hello".to_string(),
                test_workdir(),
                env,
                None,
                1024 * 1024,
            )
            .await
            .expect("spawn");

        // 等待命令完成。
        // 真实等待：store.spawn 启动真实子进程（echo hello），完成时刻由
        // OS 调度决定，虚拟时钟无法加速（start_paused 不适用）
        tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;

        let status = store.output(shell_id).await.expect("output");
        assert!(
            status.stdout.contains("hello"),
            "stdout should contain hello"
        );
        assert!(status.exited, "should be exited");
        assert_eq!(status.exit_code, Some(0));
    }

    #[tokio::test]
    async fn store_output_nonexistent_returns_not_found() {
        let store = InMemoryBackgroundShellStore::new();
        let result = store.output("nonexistent".to_string()).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, ToolError::NotFound(_)));
    }

    #[tokio::test]
    async fn store_kill_nonexistent_returns_not_found() {
        let store = InMemoryBackgroundShellStore::new();
        let result = store.kill("nonexistent".to_string()).await;
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), ToolError::NotFound(_)));
    }

    #[tokio::test]
    async fn store_kill_stops_running_process() {
        let store = InMemoryBackgroundShellStore::new();
        let env = test_env();

        // 长驻进程：Unix 用 sleep 30，Windows 用 ping 环回等待
        let long_cmd = if cfg!(windows) {
            "ping -n 30 127.0.0.1 >nul".to_string()
        } else {
            "sleep 30".to_string()
        };
        let shell_id = store
            .spawn(long_cmd, test_workdir(), env, None, 1024 * 1024)
            .await
            .expect("spawn");
        // 真实等待：确认长驻子进程仍在运行（OS 进程，虚拟时钟不适用）
        tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
        assert!(
            !store.output(shell_id.clone()).await.expect("output").exited,
            "长驻进程应仍在运行"
        );

        store.kill(shell_id.clone()).await.expect("kill");

        // kill 后 wait task 应在轮询间隔内记录退出
        for _ in 0..30 {
            if store.output(shell_id.clone()).await.expect("output").exited {
                return;
            }
            // 真实等待：轮询 kill 在 OS 侧的生效（start_paused 不适用）
            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        }
        panic!("进程在 kill 后 3s 内仍未退出");
    }

    #[tokio::test]
    async fn store_output_truncates_beyond_cap() {
        let store = InMemoryBackgroundShellStore::new();
        let env = test_env();

        // 输出远超极小 cap；缓冲应截断并带标记（进程本身正常退出）
        let flood_cmd = if cfg!(windows) {
            "for /L %i in (1,1,400) do @echo xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx".to_string()
        } else {
            "head -c 20000 /dev/zero | tr '\\0' 'x'".to_string()
        };
        let shell_id = store
            .spawn(flood_cmd, test_workdir(), env, None, 4096)
            .await
            .expect("spawn");
        // 真实等待：管道子进程写 >4KB 后退出由 OS 调度决定（start_paused 不适用）
        tokio::time::sleep(tokio::time::Duration::from_millis(800)).await;
        let status = store.output(shell_id).await.expect("output");
        assert!(status.stdout.contains("[output truncated"), "应有截断标记");
        assert!(status.stdout.len() < 20000, "缓冲不应无上限累积");
    }

    #[tokio::test]
    async fn store_kill_exited_is_idempotent() {
        let store = InMemoryBackgroundShellStore::new();
        let env = test_env();

        let shell_id = store
            .spawn("exit 0".to_string(), test_workdir(), env, None, 1024 * 1024)
            .await
            .expect("spawn");

        // 等待命令完成。
        // 真实等待：子进程退出由 OS 调度决定（start_paused 不适用）
        tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;

        // kill 已退出的 shell 应成功（幂等）
        let result = store.kill(shell_id).await;
        assert!(result.is_ok(), "kill exited shell should be idempotent");
    }

    #[tokio::test]
    async fn store_spawn_accumulates_stderr() {
        let store = InMemoryBackgroundShellStore::new();
        let env = test_env();

        let shell_id = store
            .spawn(
                "echo err >&2".to_string(),
                test_workdir(),
                env,
                None,
                1024 * 1024,
            )
            .await
            .expect("spawn");

        // 真实等待：stderr 写入与进程退出由 OS 调度决定（start_paused 不适用）
        tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;

        let status = store.output(shell_id).await.expect("output");
        assert!(status.stderr.contains("err"), "stderr should contain err");
    }

    #[tokio::test]
    async fn tool_missing_command_returns_invalid_input() {
        let store: Arc<dyn BackgroundShellStore> = Arc::new(InMemoryBackgroundShellStore::new());
        let tool = ShellBackground::new(store);
        let ctx =
            minicoding_core::tool::ToolContext::new(test_workdir().into(), "test".to_string());
        let result = tool.execute(serde_json::json!({}), &ctx).await;
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), ToolError::InvalidInput(_)));
    }

    #[tokio::test]
    async fn tool_spawn_returns_shell_id() {
        let store: Arc<dyn BackgroundShellStore> = Arc::new(InMemoryBackgroundShellStore::new());
        let tool = ShellBackground::new(Arc::clone(&store));
        let ctx =
            minicoding_core::tool::ToolContext::new(test_workdir().into(), "test".to_string());
        let result = tool
            .execute(serde_json::json!({"command": "echo hi"}), &ctx)
            .await
            .expect("execute");
        assert!(!result.is_error);
        let minicoding_core::model::ToolContent::Text(text) = result.content else {
            panic!("expected text content");
        };
        assert!(text.contains("shell_id"), "should contain shell_id: {text}");
    }

    #[tokio::test]
    async fn store_evicts_oldest_beyond_cap() {
        // 超过 MAX_TRACKED_SHELLS 后最旧条目被淘汰
        //（output 返回 NotFound），新条目仍可用。
        let store = InMemoryBackgroundShellStore::new();
        let env = test_env();
        let wd = test_workdir();

        let first_id = store
            .spawn(
                "exit 0".to_string(),
                wd.clone(),
                env.clone(),
                None,
                1024 * 1024,
            )
            .await
            .expect("first spawn");

        // 连续 spawn 超过上限：第 129 次插入必然触发淘汰（无论首个条目是否已
        // 记录退出码，min_by_key 的兜底分支都会选中全局最旧的 first_id）
        let mut last_id = String::new();
        for _ in 0..(MAX_TRACKED_SHELLS + 2) {
            last_id = store
                .spawn(
                    "exit 0".to_string(),
                    wd.clone(),
                    env.clone(),
                    None,
                    1024 * 1024,
                )
                .await
                .expect("spawn");
        }

        assert!(
            store.output(first_id.clone()).await.is_err(),
            "最旧条目应被淘汰"
        );
        // 最新条目保留且正常完成（退出码由 wait task 100ms 轮询记录，需等待）
        for _ in 0..30 {
            if store
                .output(last_id.clone())
                .await
                .expect("最新条目应保留")
                .exited
            {
                return;
            }
            // 真实等待：轮询 wait task 对真实子进程的退出码记录（start_paused 不适用）
            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        }
        panic!("最新条目在 3s 内未完成");
    }

    #[test]
    fn tool_side_effect_is_command() {
        let store: Arc<dyn BackgroundShellStore> = Arc::new(InMemoryBackgroundShellStore::new());
        let tool = ShellBackground::new(store);
        assert_eq!(tool.side_effect(), SideEffect::Command);
    }

    #[tokio::test]
    async fn read_capped_to_buffer_preserves_multibyte_utf8_across_4kib_boundary() {
        // 4095 字节 ASCII + 3 字节中文 "中"（跨越 4096 字节 chunk 边界）
        let mut payload = vec![b'a'; 4095];
        payload.extend_from_slice("中文测试".as_bytes());
        let buf = Arc::new(Mutex::new(String::new()));
        read_capped_to_buffer(std::io::Cursor::new(payload), Arc::clone(&buf), 8192).await;
        let out = buf.lock().await.clone();
        assert!(
            !out.contains('\u{FFFD}'),
            "跨 4 KiB 边界的多字节 UTF-8 字符不得损坏为 U+FFFD"
        );
        assert!(out.ends_with("中文测试"));
    }

    #[test]
    fn tool_schema_has_correct_name() {
        let store: Arc<dyn BackgroundShellStore> = Arc::new(InMemoryBackgroundShellStore::new());
        let tool = ShellBackground::new(store);
        assert_eq!(tool.name(), "shell.background");
    }
}
