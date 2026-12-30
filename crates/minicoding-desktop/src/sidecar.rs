//! sidecar 进程管理：启动 `minicoding serve` 作为子进程，读取监听端口。
//!
//! 详见 `docs/architecture.md`。
//!
//! `desktop` feature 启用时额外提供 Tauri `AppHandle` 版本（通过 `tauri-plugin-shell`
//! 的 sidecar API）；未启用时 `spawn_sidecar_standalone` 用 `tokio::process` 直接启动。

use crate::SessionInfo;
use anyhow::{Context, Result};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

// `app.state::<T>()` / `app.manage(...)` 来自 `tauri::Manager`（main.rs 已导入，
// 本文件独立使用需显式引入；CI 的 desktop feature build 会因缺失而失败）。
#[cfg(feature = "desktop")]
use tauri::Manager;
// sidecar 退出事件（rx 耗尽时 emit 到前端）。
#[cfg(feature = "desktop")]
use tauri::Emitter;

/// sidecar 启动后等待端口输出的超时时间。
const SIDECAR_TIMEOUT: Duration = Duration::from_secs(10);

/// 独立模式（非 Tauri 插件）托管的 sidecar 进程句柄：防止 `spawn_sidecar_standalone` 返回时
/// 触发 `kill_on_drop` 立即误杀刚启动的 sidecar。
static STANDALONE_SIDECAR: std::sync::Mutex<Option<tokio::process::Child>> =
    std::sync::Mutex::new(None);

/// 终止独立模式启动的 sidecar 子进程（若存在）。
pub fn kill_standalone_sidecar() {
    let prev = STANDALONE_SIDECAR
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    if let Some(mut child) = prev {
        let _ = child.start_kill();
    }
}

/// 将非敏感 provider 配置格式化为 `--flag=value` 形式 CLI 参数，避免含前导 `-` 或控制字符的值引发参数歧义。
fn format_provider_args(provider: &minicoding_core::config::ProviderConfig) -> Vec<String> {
    let mut args = Vec::new();
    let push_opt = |args: &mut Vec<String>, flag: &str, raw: &str| {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !trimmed.chars().any(char::is_control) {
            args.push(format!("{flag}={trimmed}"));
        }
    };
    push_opt(&mut args, "--provider", &provider.default);
    if let Some(ref name) = provider.name {
        push_opt(&mut args, "--provider-name", name);
    }
    push_opt(&mut args, "--api-base", &provider.api_base);
    push_opt(&mut args, "--model", &provider.model);
    args
}

/// 从 `config.toml` 构造 provider 非敏感配置的 CLI 参数。
///
/// 读 `~/.minicoding/config.toml` 的 `[provider]` 段，返回 `--provider`/`--provider-name`/
/// `--api-base`/`--model` 参数。**不传 `--api-key`**（C-04：API key 由 sidecar 自己读
/// keyring，不通过参数/env 传递，避免 `/proc/<pid>/cmdline` 泄露凭证）。
fn build_provider_args_from_config() -> Vec<String> {
    match crate::config::get_provider_config() {
        Ok(provider) => format_provider_args(&provider),
        Err(e) => {
            log::warn!("读取 provider 配置失败，sidecar 用默认值: {e}");
            Vec::new()
        }
    }
}

/// 启动 `minicoding serve` sidecar 并返回监听端口（独立版本，无 Tauri 依赖）。
///
/// sidecar 命令：`minicoding serve --bind 127.0.0.1:0 [--web <dir>] [--provider ...]`
/// 启动后在 stdout 输出实际监听端口（如 `listening on 127.0.0.1:12345`）。
///
/// provider 非敏感配置（`api_base`/`model`/`name`）从 `config.toml` 读取并通过 CLI 参数传递；
/// API key 由 sidecar 自己读 keyring（C-04，不通过参数/env 传）。
///
/// # Errors
/// - sidecar 二进制未找到；
/// - 启动超时（10s 内未输出端口）；
/// - 端口解析失败。
pub async fn spawn_sidecar_standalone() -> Result<SessionInfo> {
    let bin = std::env::var("MINICODING_SERVER_BIN").unwrap_or_else(|_| "minicoding".to_string());

    let web_dir = crate::resolve_web_dir();
    // Pass auth token via MINICODING_AUTH_TOKEN env var instead of argv (C-04).
    let token = minicoding_core::util::generate_auth_token();
    let mut cmd = Command::new(&bin);
    cmd.args(["serve", "--bind", "127.0.0.1:0"]);
    cmd.env("MINICODING_AUTH_TOKEN", &token);
    // 注入 provider 非敏感配置（从 config.toml 读取）
    cmd.args(build_provider_args_from_config());
    if let Some(dir) = &web_dir {
        cmd.args(["--web", dir.as_str()]);
    }
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    // Windows：sidecar 是控制台子系统程序，不加此标志会随 GUI 主程序弹出
    // 第二个控制台窗口（tauri shell sidecar 路径由插件内置同款标志）
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

    let mut child = cmd
        .spawn()
        .with_context(|| format!("启动 sidecar 失败: {bin}"))?;
    let pid = child.id().context("无法获取 sidecar PID")?;

    let stdout = child.stdout.take().context("sidecar stdout 不可用")?;
    let stderr = child.stderr.take();
    // 立即并发排空 stderr，避免 sidecar 启动期向 stderr 输出超过 4 KiB 管道缓冲区时阻塞写端，
    // 导致 stdout 永远来不及打印监听端口而触发虚假 10s 超时死锁。
    let stderr_task = stderr.map(|err_pipe| {
        tokio::spawn(async move {
            let mut err_reader = BufReader::new(err_pipe).lines();
            while let Ok(Some(line)) = err_reader.next_line().await {
                log::warn!("sidecar stderr: {}", redact_token_line(&line));
            }
        })
    });
    let mut reader = BufReader::new(stdout).lines();

    let port = match tokio::time::timeout(SIDECAR_TIMEOUT, async {
        while let Ok(Some(line)) = reader.next_line().await {
            log::info!("sidecar stdout: {}", redact_token_line(&line));
            if let Some(p) = parse_port(&line) {
                return Ok(p);
            }
        }
        anyhow::bail!("sidecar 未输出端口信息")
    })
    .await
    .context("sidecar 启动超时")
    {
        Ok(Ok(p)) => p,
        Ok(Err(e)) | Err(e) => {
            let _ = child.start_kill();
            if let Some(task) = stderr_task {
                task.abort();
            }
            return Err(e);
        }
    };

    // 托管子进程句柄，防止函数返回时触发 kill_on_drop 立即杀死刚启动的 sidecar；
    // 若此前已有旧 standalone sidecar，先终止旧实例避免孤儿进程。
    {
        let mut guard = STANDALONE_SIDECAR
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(mut old) = guard.replace(child) {
            let _ = old.start_kill();
        }
    }
    // 后台持续排空 stdout 管道，避免管道关闭触发 BrokenPipe 或缓冲区写满阻塞 sidecar。
    tokio::spawn(async move {
        while let Ok(Some(line)) = reader.next_line().await {
            log::info!("sidecar: {}", redact_token_line(&line));
        }
    });

    log::info!("sidecar 已启动: port={port}, pid={pid}");
    Ok(SessionInfo { port, pid, token })
}

/// 从 sidecar 输出行解析监听端口。
///
/// 优先匹配 server 启动时输出的**机读行**
/// `MINICODING_LISTENING_PORT=<port>`（不受 ANSI 色码/日志格式漂移影响）；
/// 未命中时回退启发式：
/// - `listening on 127.0.0.1:12345`
/// - `minicoding-server 启动`（tracing 日志含 addr 字段）
/// - `addr=127.0.0.1:12345`
/// - `port: 3000 ready`（冒号后允许空白）
#[must_use]
fn parse_port(line: &str) -> Option<u16> {
    let line = line.trim();
    // 1. 机读行（首选）
    if let Some(rest) = line.strip_prefix("MINICODING_LISTENING_PORT=") {
        let port_str: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if let Ok(p) = port_str.parse::<u16>()
            && (1024..=65535).contains(&p)
        {
            return Some(p);
        }
    }
    // 2. 旧启发式回退：仅匹配明确包含监听/地址/端口语境的行，避免误匹配 URL/时间戳里的 `:NNNN`。
    let lower = line.to_ascii_lowercase();
    if lower.starts_with("server_token=")
        || !(lower.contains("listening")
            || lower.contains("addr=")
            || lower.contains("port:")
            || lower.contains("127.0.0.1:")
            || lower.contains("[::1]:"))
    {
        return None;
    }
    let idx = line.rfind(':')?;
    let rest = line[idx + 1..].trim_start();
    let port_str: String = rest.chars().take_while(char::is_ascii_digit).collect();
    let p = port_str.parse::<u16>().ok()?;
    (1024..=65535).contains(&p).then_some(p)
}

/// 日志脱敏：清洗 `SERVER_TOKEN=<token>` 及同行其余凭证模式，避免混合日志泄露第二枚密钥（C-04）。
#[must_use]
fn redact_token_line(line: &str) -> String {
    if let Some(pos) = line.find("SERVER_TOKEN=") {
        let prefix = minicoding_core::policy::redact(&line[..pos]);
        let rest = &line[pos + "SERVER_TOKEN=".len()..];
        let token = rest.split_whitespace().next().unwrap_or("");
        let tail = minicoding_core::policy::redact(&rest[token.len()..]);
        return format!(
            "{prefix}SERVER_TOKEN={}{tail}",
            minicoding_core::util::mask_token(token)
        );
    }
    minicoding_core::policy::redact(line)
}

// ─── Tauri 集成（feature gate `desktop`）────────────────────────────────────

/// 全局 sidecar 进程句柄（Tauri 版 sidecar 的 `CommandChild`）。
///
/// `tauri-plugin-shell` 的 `CommandChild` 不提供 Drop 自动终止，
/// 因此将句柄存入 managed state，在 `RunEvent::Exit` 时由 [`kill_sidecar`] 显式清理。
#[cfg(feature = "desktop")]
pub struct SidecarProcess(pub std::sync::Mutex<Option<tauri_plugin_shell::process::CommandChild>>);

#[cfg(feature = "desktop")]
impl Default for SidecarProcess {
    fn default() -> Self {
        Self(std::sync::Mutex::new(None))
    }
}

/// 终止 sidecar 进程（应用退出/重启时调用）。
///
/// `CommandChild::kill` 消费自身（从 state 中 `take` 后调用），幂等：未启动过
/// sidecar 或已 kill 过时无操作。kill 之后追加按 PID 的 OS 级兜底强杀——插件
/// `kill` 在个别平台（Windows 句柄失效等）可能失败，孤儿进程残留即用户可感知
/// 的 bug；对已退出 PID 的重复强杀是无害 no-op（错误码忽略）。
#[cfg(feature = "desktop")]
pub fn kill_sidecar(app: &tauri::AppHandle) {
    let state = app.state::<SidecarProcess>();
    let Some(child) = state
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
    else {
        return;
    };
    let pid = child.pid();
    match child.kill() {
        Ok(()) => log::info!("sidecar 已终止（应用退出清理）"),
        Err(e) => log::warn!("sidecar 终止失败: {e}"),
    }
    force_kill_by_pid(pid);
}

/// 按 PID OS 级强杀（best-effort，错误静默——仅作 `CommandChild::kill` 的兜底）。
#[cfg(feature = "desktop")]
fn force_kill_by_pid(pid: u32) {
    #[cfg(windows)]
    {
        // CREATE_NO_WINDOW：本函数在 GUI 子系统进程内执行，避免闪烁控制台窗口。
        // `std::process::Command` 的 `creation_flags` 需显式引入 trait（局部
        // 导入避免非 desktop feature 的 Windows 构建报 unused import）；
        // `tokio::process::Command` 同名方法为固有方法，无需此导入。
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .creation_flags(0x0800_0000)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

/// Tauri `WebView` origin allowlist (`http://tauri.localhost` on Windows, `tauri://localhost` on macOS/Linux).
///
/// Passed explicitly to the sidecar via `--cors-origin` while preserving strict token authentication.
#[cfg(feature = "desktop")]
const TAURI_WEBVIEW_ORIGINS: &[&str] = &["http://tauri.localhost", "tauri://localhost"];

/// 启动 sidecar（Tauri 版本，通过 `tauri-plugin-shell` sidecar API）。
///
/// 仅 `desktop` feature 启用时可用。生产模式下 sidecar 二进制通过
/// `tauri.conf.json` 的 `externalBin` 打包。
///
/// # Errors
///
/// - sidecar 二进制配置错误（`tauri.conf.json` 的 `externalBin` 未正确设置）
/// - sidecar 进程启动失败（二进制缺失或权限不足）
/// - 端口解析失败（sidecar stdout 未输出 `PORT=` 行或格式错误）
#[cfg(feature = "desktop")]
pub async fn spawn_sidecar(app: &tauri::AppHandle) -> Result<SessionInfo> {
    use tauri_plugin_shell::ShellExt;
    use tauri_plugin_shell::process::CommandEvent;

    let sidecar = app
        .shell()
        .sidecar("minicoding-server-sidecar")
        .map_err(|e| anyhow::anyhow!("sidecar 配置错误: {e}"))?;

    let web_dir = crate::resolve_web_dir();
    // Pass auth token via MINICODING_AUTH_TOKEN env var instead of argv (C-04).
    let token = minicoding_core::util::generate_auth_token();
    let mut args: Vec<String> = vec!["serve".into(), "--bind".into(), "127.0.0.1:0".into()];
    // WebView origin 加白（见 [`TAURI_WEBVIEW_ORIGINS`] 文档）
    for origin in TAURI_WEBVIEW_ORIGINS {
        args.push("--cors-origin".into());
        args.push((*origin).into());
    }
    // 注入 provider 非敏感配置（从 config.toml 读取，API key 由 sidecar 读 keyring）
    args.extend(build_provider_args_from_config());
    if let Some(dir) = &web_dir {
        args.push("--web".into());
        args.push(dir.to_string());
    }

    let (mut rx, child) = sidecar
        .args(&args)
        .env("MINICODING_AUTH_TOKEN", &token)
        .spawn()
        .map_err(|e| anyhow::anyhow!("sidecar 启动失败: {e}"))?;
    let pid = child.pid();

    // 保存 child 句柄到 managed state：`CommandChild` 无 Drop 清理，退出时
    // 由 `RunEvent::Exit` → `kill_sidecar` 显式终止（防孤儿进程）。
    // 覆盖前如果已有旧 child，先 kill（旧 sidecar
    // 含独立 token 的 HTTP server 成孤儿进程）。
    {
        let state = app.state::<SidecarProcess>();
        let mut guard = state
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(old) = guard.take() {
            let old_pid = old.pid();
            log::info!("检测到旧 sidecar 进程，正在终止...");
            let _ = old.kill();
            force_kill_by_pid(old_pid);
        }
        *guard = Some(child);
    }

    let port = match tokio::time::timeout(SIDECAR_TIMEOUT, async {
        while let Some(event) = rx.recv().await {
            match event {
                CommandEvent::Stdout(line_bytes) => {
                    let line = String::from_utf8_lossy(&line_bytes);
                    log::info!("sidecar stdout: {}", redact_token_line(line.trim()));
                    if let Some(p) = parse_port(&line) {
                        return Ok(p);
                    }
                }
                CommandEvent::Stderr(line_bytes) => {
                    let line = String::from_utf8_lossy(&line_bytes);
                    log::warn!("sidecar stderr: {}", redact_token_line(line.trim()));
                }
                _ => {}
            }
        }
        anyhow::bail!("sidecar 未输出端口信息")
    })
    .await
    .context("sidecar 启动超时")
    {
        Ok(Ok(p)) => p,
        Ok(Err(e)) | Err(e) => {
            // 超时或启动异常时立即清理已登记的半启动 sidecar，避免残留孤儿进程。
            kill_sidecar(app);
            return Err(e);
        }
    };

    // 端口解析后继续在后台消费 sidecar 日志；通道关闭说明 sidecar 已退出，向前端发 `sidecar-exited`。
    let app_handle = app.clone();
    tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            match event {
                CommandEvent::Stdout(line_bytes) => {
                    let line = String::from_utf8_lossy(&line_bytes);
                    log::info!("sidecar: {}", redact_token_line(line.trim()));
                }
                CommandEvent::Stderr(line_bytes) => {
                    let line = String::from_utf8_lossy(&line_bytes);
                    log::warn!("sidecar: {}", redact_token_line(line.trim()));
                }
                _ => {}
            }
        }
        // rx 耗尽 = sidecar 进程已退出
        log::error!("minicoding-server sidecar 进程已退出（崩溃或被终止）");
        let _ = app_handle.emit("sidecar-exited", ());
    });

    log::info!("Tauri sidecar 已启动: port={port}, pid={pid}");
    Ok(SessionInfo { port, pid, token })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_port_extracts_valid_port() {
        assert_eq!(parse_port("listening on 127.0.0.1:12345"), Some(12345));
        assert_eq!(parse_port("addr=127.0.0.1:8080"), Some(8080));
        assert_eq!(parse_port("port: 3000 ready"), Some(3000));
    }

    #[test]
    fn parse_port_rejects_invalid() {
        assert_eq!(parse_port("no port here"), None);
        assert_eq!(parse_port("port: 80"), None);
        assert_eq!(parse_port("port: 99999"), None);
    }

    #[test]
    fn redact_token_line_redacts_mixed_credentials_on_same_line() {
        let line = "Bearer secret-top-123 SERVER_TOKEN=01ABCDEF9999999999 OPENAI_API_KEY=sk-proj-1234567890abcdef";
        let out = redact_token_line(line);
        assert!(!out.contains("secret-top-123"), "{out}");
        assert!(!out.contains("01ABCDEF9999999999"), "{out}");
        assert!(!out.contains("sk-proj-1234567890abcdef"), "{out}");
        assert!(out.contains("SERVER_TOKEN=01AB***"), "{out}");
    }

    #[test]
    fn format_provider_args_uses_equals_syntax_and_skips_blank_or_control_values() {
        let cfg = minicoding_core::config::ProviderConfig {
            default: "openai".into(),
            name: Some("   ".into()),
            api_base: "https://example.com/v1".into(),
            api_key: "sk-must-not-appear".into(),
            model: "-weird-model".into(),
            ..Default::default()
        };
        let args = format_provider_args(&cfg);
        assert_eq!(
            args,
            vec![
                "--provider=openai",
                "--api-base=https://example.com/v1",
                "--model=-weird-model",
            ]
        );
        assert!(args.iter().all(|a| !a.contains("sk-must-not-appear")));

        let bad = minicoding_core::config::ProviderConfig {
            default: "openai".into(),
            name: Some("bad\nname".into()),
            api_base: "https://example.com/v1".into(),
            model: "gpt-4o\r\n--evil".into(),
            ..Default::default()
        };
        let bad_args = format_provider_args(&bad);
        assert_eq!(
            bad_args,
            vec!["--provider=openai", "--api-base=https://example.com/v1"]
        );
    }
}
