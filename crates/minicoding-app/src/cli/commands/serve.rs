//! `serve` 子命令：启动 HTTP/SSE server（`serve` feature）或 ACP stdio server。
//!
//! 默认通过 `minicoding serve` 统一入口构造 `ServerConfig` 并调用 `crate::server::serve`。
//!
//! `--acp` 时切换为 ACP stdio 模式：支持 ACP（Agent Client Protocol）的客户端
//! （如 Zed / `JetBrains`）通过 JSON-RPC over stdio 嵌入 minicoding，复用 `SessionManager`
//! + `ServerPrompter`，不启动 HTTP server。
//!
//! ```text
//! minicoding serve --bind 127.0.0.1:8080
//! minicoding serve --port 8080
//! minicoding serve --acp                 # stdio ACP server（Zed / JetBrains）
//! ```

use anyhow::{Context, Result};
use camino::Utf8PathBuf;
use clap::Args;

/// `serve` 子命令参数。
#[allow(clippy::struct_excessive_bools)]
#[derive(Args, Debug)]
pub struct ServeCommand {
    /// 监听地址（如 `127.0.0.1:8080`）。与 `--port` 互斥。
    #[arg(long, conflicts_with = "port")]
    bind: Option<String>,

    /// 监听端口（绑定 `127.0.0.1:<port>`，便捷写法）。与 `--bind` 互斥。
    #[arg(long, conflicts_with = "bind")]
    port: Option<u16>,

    /// LLM provider 协议类型（`openai` / `openai-responses`，默认从 `config.toml` 读取）。
    #[arg(long, env = "OPENAI_PROVIDER")]
    provider: Option<String>,

    /// Provider 自定义显示名（用于日志/metrics，不影响协议分派）。
    ///
    /// 连接 `OpenAI` 兼容 API（DeepSeek/Moonshot/vLLM 等）时，设置可读名称使日志
    /// 显示 `provider=deepseek` 而非 `provider=openai`。未设置时回退到 `--provider` 值。
    #[arg(long, env = "MINICODING_PROVIDER_NAME")]
    provider_name: Option<String>,

    /// API base URL（省略时按 provider 选默认）。
    #[arg(long, env = "OPENAI_API_BASE")]
    api_base: Option<String>,

    /// API key（本机环回 `OpenAI` 兼容端点可省略）。
    #[arg(long, env = "OPENAI_API_KEY")]
    api_key: Option<String>,

    /// 模型名称（默认从 `config.toml` 读取）。
    #[arg(long, env = "OPENAI_MODEL")]
    model: Option<String>,

    /// 工作目录。
    #[arg(long, default_value = ".")]
    workdir: String,

    /// 系统 prompt 覆盖。
    #[arg(long)]
    system: Option<String>,

    /// 权限交互超时（秒）。
    #[arg(long, default_value_t = 300)]
    permission_timeout_sec: u64,

    /// 静态资源目录（`--web`，托管前端 SPA）。
    ///
    /// 设为前端构建产物目录（如 `crates/minicoding-web/dist`）时，HTTP server
    /// 用 `ServeDir` 托管静态文件，`GET /` 返回 `index.html`，支持 SPA history
    /// 路由。仅 HTTP 模式生效（`--acp` 忽略）。
    #[arg(long)]
    web: Option<String>,

    /// CORS 允许的来源（M9 `--cors-origin`，可多次指定，见 `design.md` §26.6）。
    ///
    /// 默认（不指定）仅允许本机来源（`localhost`/`127.0.0.1`/`[::1]`）；指定后仅允许
    /// 列出的来源精确匹配。桌面模式同源无需配置。仅 HTTP 模式生效。
    #[arg(long = "cors-origin")]
    cors_origins: Vec<String>,

    /// API 鉴权 token。省略时自动生成并打印 `SERVER_TOKEN=<t>`。仅 HTTP 模式生效。
    #[arg(long)]
    auth_token: Option<String>,

    /// 关闭 API 鉴权（仅限本机隔离环境；任意进程可完全控制 Agent）。仅 HTTP 模式生效。
    #[arg(long, default_value_t = false)]
    no_auth: bool,

    /// 安全预设（`auto`/`read-only`/`external-sandbox`/`full-access`，见
    /// `security.md` §2.6）。`full-access` = 沙箱外全自动（BypassPermissions +
    /// DangerFullAccess），仅受信容器内使用（C-22 red 警告）。
    #[arg(long, default_value = "auto")]
    preset: String,

    /// `--preset full-access` 的二次确认旗标（C-22）——与 `exec
    /// --i-understand-full-access` 对齐。缺失时 `full-access` 拒绝启动，
    /// 防止无人值守/误配置下静默进入沙箱外全自动模式。
    #[arg(long, default_value_t = false)]
    i_understand_full_access: bool,

    /// 切换为 ACP stdio server 模式：支持 ACP（Agent Client Protocol）
    /// 的客户端（如 Zed 编辑器）通过 JSON-RPC over stdio 嵌入 minicoding。
    ///
    /// 启用后 `--bind`/`--port` 被忽略（不启动 HTTP server）；`--provider`/
    /// `--api-base`/`--api-key`/`--model`/`--workdir`/`--system`/
    /// `--permission-timeout-sec` 仍生效（用于构造默认 `ServerRuntimeParams`）。
    ///
    /// 协议：JSON-RPC 2.0 over stdio（标准 ACP v1/v2 NDJSON 帧）。
    /// 方法：`initialize`/`session/new`/`session/load`/`session/list`/`session/close`/`session/delete`/
    /// `session/prompt`/`session/cancel`/`session/set_mode` + 双向 `session/request_permission`。
    #[arg(long, default_value_t = false)]
    acp: bool,
}

/// 从 `config.toml` 与命令行覆盖项解析出的统一 Server Provider / 上下文配置。
#[derive(Debug, Clone)]
pub struct ResolvedServeConfig {
    pub provider_kind: String,
    pub provider_name: Option<String>,
    pub api_base: String,
    pub api_key: String,
    pub model: String,
    /// 模型参数/上下文默认值：`config.toml` > 内置默认。
    pub timeout_sec: u64,
    pub max_retries: u32,
    pub small_model: Option<String>,
    pub turn_timeout_sec: u64,
    pub compress: bool,
}

/// 统一解析 `config.toml` + CLI/env 覆盖项（配置解析失败时打印告警而非静默吞错）。
#[must_use]
pub fn resolve_serve_provider_config(
    provider: Option<&str>,
    provider_name: Option<&str>,
    api_base: Option<&str>,
    api_key: Option<&str>,
    model: Option<&str>,
) -> ResolvedServeConfig {
    let file_config = match minicoding_core::config::load_config() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("警告: 配置文件解析失败，已回退默认值（provider 与模型将被重置）: {e}");
            minicoding_core::config::RuntimeConfig::default()
        }
    };
    let file_provider = &file_config.provider;

    let provider_kind = provider.map_or_else(|| file_provider.default.clone(), str::to_owned);
    let provider_name = provider_name
        .map(str::to_owned)
        .or_else(|| file_provider.name.clone());
    let model = model.map_or_else(|| file_provider.model.clone(), str::to_owned);

    // api_base：CLI > config.toml > OpenAI 默认端点
    let file_api_base = if file_provider.api_base.is_empty() {
        "https://api.openai.com/v1".to_string()
    } else {
        file_provider.api_base.clone()
    };
    let resolved_api_base = api_base.map_or_else(|| file_api_base.clone(), str::to_owned);

    // C-04 防护：当最终 api_base 为本机环回端点（如本地 Ollama/vLLM）时，
    // 绝不将 config.toml 的云端密钥或宿主环境 OPENAI_API_KEY 自动外发至本机服务；
    // 仅保留显式传入且与环境云端密钥不同的 CLI --api-key。
    let resolved_is_loopback = minicoding_providers::is_loopback_api_base(&resolved_api_base);
    let file_was_remote = !minicoding_providers::is_loopback_api_base(&file_api_base);
    let env_api_key = std::env::var("OPENAI_API_KEY").ok();
    let env_base_is_loopback = std::env::var("OPENAI_API_BASE")
        .is_ok_and(|b| minicoding_providers::is_loopback_api_base(&b));
    let api_key = match api_key {
        Some(k)
            if resolved_is_loopback
                && !env_base_is_loopback
                && env_api_key.as_deref() == Some(k) =>
        {
            String::new()
        }
        Some(k) => k.to_owned(),
        None if resolved_is_loopback && file_was_remote => String::new(),
        None => file_provider.api_key.clone(),
    };

    ResolvedServeConfig {
        provider_kind,
        provider_name,
        api_base: resolved_api_base,
        api_key,
        model,
        timeout_sec: file_provider.timeout_sec,
        max_retries: file_provider.max_retries,
        small_model: file_provider.small.as_ref().map(|s| s.model.clone()),
        turn_timeout_sec: file_config.context.turn_timeout_sec,
        compress: file_config.context.compress,
    }
}

fn resolve_provider_config(cmd: &ServeCommand) -> ResolvedServeConfig {
    resolve_serve_provider_config(
        cmd.provider.as_deref(),
        cmd.provider_name.as_deref(),
        cmd.api_base.as_deref(),
        cmd.api_key.as_deref(),
        cmd.model.as_deref(),
    )
}

/// 快捷入口：`minicoding acp` 直通标准 ACP v1 NDJSON stdio server（等价于 `minicoding serve --acp`）。
///
/// # Errors
/// ACP 帧解析、配置或 stdio IO 错误时返回错误。
pub async fn run_serve_acp_command(cmd: &ServeCommand) -> Result<()> {
    run_as_acp_server(cmd).await
}

/// 运行 `serve` 子命令：根据 `--acp` 分派到 ACP stdio 模式，默认启动 HTTP/SSE server。
///
/// # Errors
/// - bind 地址解析失败（HTTP 模式）；
/// - server 运行时错误（bind 冲突、IO 错误等）；
/// - ACP 模式下帧解析或 stdio IO 错误。
pub async fn run_serve_command(cmd: &ServeCommand) -> Result<()> {
    // `--acp` 切换为 ACP stdio server 模式
    if cmd.acp {
        return run_as_acp_server(cmd).await;
    }

    // 默认：HTTP/SSE server
    let bind_str = cmd
        .bind
        .clone()
        .or_else(|| cmd.port.map(|p| format!("127.0.0.1:{p}")))
        .unwrap_or_else(|| "127.0.0.1:8080".to_string());
    let bind: std::net::SocketAddr = bind_str
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid bind address `{bind_str}`: {e}"))?;

    validate_http_startup_guards(bind, cmd.no_auth, &cmd.preset, cmd.i_understand_full_access)?;

    // 解析 provider 配置（CLI > env > config.toml > 默认）
    let resolved = resolve_provider_config(cmd);
    let auth_token = resolve_http_auth_token(cmd.auth_token.clone(), cmd.no_auth);

    let cfg = crate::server::ServerConfig {
        bind,
        auth_token,
        provider_kind: resolved.provider_kind,
        provider_name: resolved.provider_name,
        api_base: resolved.api_base,
        api_key: resolved.api_key,
        model: resolved.model,
        workdir: Utf8PathBuf::from(&cmd.workdir),
        system: cmd.system.clone(),
        permission_timeout_sec: cmd.permission_timeout_sec,
        web_dir: cmd.web.as_deref().map(Utf8PathBuf::from),
        cors_origins: cmd.cors_origins.clone(),
        preset: cmd.preset.clone(),
        timeout_sec: resolved.timeout_sec,
        max_retries: resolved.max_retries,
        small_model: resolved.small_model,
        turn_timeout_sec: resolved.turn_timeout_sec,
        compress: resolved.compress,
    };

    crate::server::serve(cfg)
        .await
        .context("HTTP server 运行失败")
}

/// HTTP Server 启动期安全守卫（`minicoding serve` 单一事实源）。
///
/// # Errors
/// 非本机绑定且禁用鉴权，或启用 `full-access` 但未确认 `--i-understand-full-access` 时返回错误。
pub fn validate_http_startup_guards(
    bind: std::net::SocketAddr,
    no_auth: bool,
    preset: &str,
    i_understand_full_access: bool,
) -> Result<()> {
    if no_auth && !bind.ip().is_loopback() {
        anyhow::bail!(
            "拒绝启动：`--no-auth`（关闭鉴权）与 `--bind {bind}`（非本机地址）组合 = \
             无鉴权远程控制面。请提供 `--auth-token`/`MINICODING_AUTH_TOKEN` 启用鉴权后 \
             再绑定非本机地址。"
        );
    }
    if preset == "full-access" && !i_understand_full_access {
        anyhow::bail!(
            "拒绝启动：`--preset full-access` 属高危配置（C-22：沙箱外全自动）。\
             请显式附加 `--i-understand-full-access` 确认仅在受信隔离容器内使用。"
        );
    }
    Ok(())
}

/// 解析 HTTP Server 鉴权 Token 并按来源输出。
///
/// 当 Token 来自 `MINICODING_AUTH_TOKEN`（如 Desktop sidecar 注入）时仅打印掩码，避免明文落日志（C-04）。
#[must_use]
pub fn resolve_http_auth_token(cli_token: Option<String>, no_auth: bool) -> Option<String> {
    let env_token = std::env::var("MINICODING_AUTH_TOKEN")
        .ok()
        .filter(|v| !v.is_empty());
    if no_auth {
        eprintln!(
            "WARNING: API 鉴权已禁用（--no-auth）：本机任意进程可读取会话、代答权限、执行命令"
        );
        return None;
    }
    if let Some(t) = cli_token.filter(|v| !v.is_empty()) {
        if env_token.as_deref() == Some(t.as_str()) {
            println!(
                "SERVER_TOKEN={} (from MINICODING_AUTH_TOKEN)",
                minicoding_core::util::mask_token(&t)
            );
        } else {
            println!("SERVER_TOKEN={t}");
        }
        return Some(t);
    }
    if let Some(t) = env_token {
        println!(
            "SERVER_TOKEN={} (from MINICODING_AUTH_TOKEN)",
            minicoding_core::util::mask_token(&t)
        );
        return Some(t);
    }
    let t = crate::server::generate_auth_token();
    println!("SERVER_TOKEN={t}");
    Some(t)
}

/// 启动 ACP stdio server：构造 `SessionManager` + 默认 `ServerRuntimeParams`，
/// 调 `crate::server::serve_acp` 阻塞当前 task。
async fn run_as_acp_server(cmd: &ServeCommand) -> Result<()> {
    use crate::server::ServerRuntimeParams;

    let resolved = resolve_provider_config(cmd);
    let (preset_mode, preset_policy) = resolve_stdio_preset(cmd)?;
    let params = ServerRuntimeParams {
        provider_kind: resolved.provider_kind,
        provider_name: resolved.provider_name,
        api_base: resolved.api_base,
        api_key: resolved.api_key,
        model: resolved.model,
        workdir: Utf8PathBuf::from(&cmd.workdir),
        system: cmd.system.clone(),
        permission_mode: preset_mode,
        sandbox_policy: preset_policy,
        timeout_sec: resolved.timeout_sec,
        max_retries: resolved.max_retries,
        small_model: resolved.small_model,
        turn_timeout_sec: resolved.turn_timeout_sec,
        compress: resolved.compress,
    };

    let permission_timeout = std::time::Duration::from_secs(cmd.permission_timeout_sec);
    let mgr = std::sync::Arc::new(crate::server::SessionManager::new(
        params,
        permission_timeout,
    ));

    crate::server::serve_acp(mgr)
        .await
        .map_err(|e| anyhow::anyhow!("ACP server 运行失败: {e}"))
}

/// stdio 模式的 `--preset` 解析（复用 server `build_preset_policy`）。
fn resolve_stdio_preset(
    cmd: &ServeCommand,
) -> anyhow::Result<(
    minicoding_core::policy::PermissionMode,
    minicoding_core::sandbox::SandboxPolicy,
)> {
    let workdir = Utf8PathBuf::from(&cmd.workdir);
    let preset = cmd.preset.as_str();
    let parsed =
        minicoding_core::policy::Preset::parse(preset).map_err(|e| anyhow::anyhow!("{e}"))?;
    if parsed.requires_confirmation() && !cmd.i_understand_full_access {
        anyhow::bail!(
            "--preset full-access 需同时传入 --i-understand-full-access 以确认放弃 OS 级隔离（C-22）。\n\
             警告：full-access 将完全禁用内核级沙箱隔离（DangerFullAccess），\
             模型可在工作区外任意读写、执行命令、访问网络且无需逐次审批。\
             仅在受信容器/虚拟机内使用。"
        );
    }
    let (mode, policy, warning) = crate::server::http::build_preset_policy(preset, &workdir)
        .map_err(|e| anyhow::anyhow!("{} (status {})", e.message, e.status))?;
    if let Some(w) = warning {
        tracing::warn!("{w}");
    }
    Ok((mode, policy))
}
