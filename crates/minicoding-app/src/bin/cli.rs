//! # minicoding-cli
//!
//! CLI frontend：命令行入口。
//!
//! 解析参数、加载配置、构建 `Runtime`、驱动会话、渲染输出。零业务逻辑——所有决策委托
//! `Runtime`；CLI 只做 IO 与渲染。
//!
//! ## 能力
//!
//! - 单次提问模式：`minicoding "你的问题"`（M1）
//! - 交互会话模式：`minicoding --session` 进入多轮 REPL（M2）
//! - 恢复会话：`minicoding --resume <id>` 继续历史会话（M3）
//! - 回放会话：`minicoding --replay <id>`（默认禁副作用，C-06）
//! - 分叉会话：`minicoding --fork-session <id>`
//! - 会话管理：`minicoding session list`/`delete <id>`
//! - Plan 模式启动：`minicoding --plan` 进入只读规划模式
//! - REPL 斜杠命令：`/plan`/`/undo`/`/help`/`/quit`
//! - 流式 token 渲染（实时打印到 stdout）
//! - 配置从环境变量或默认值加载（`OPENAI_API_KEY`/`OPENAI_API_BASE`/`OPENAI_MODEL`）
//! - 只读工具组（`fs.read`/`fs.list`/`fs.glob`/`fs.grep`）自动注册
//!
//! ## 退出码
//!
//! 成功 0；运行时错误 1；配置错误 2；中断 130。
//!
//! 详见 `docs/getting-started.md`。

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use minicoding_app::cli::builder::{self, SessionLoadMode};
#[cfg(feature = "mcp")]
use minicoding_app::cli::commands::McpCommand;
#[cfg(feature = "serve")]
use minicoding_app::cli::commands::ServeCommand;
use minicoding_app::cli::commands::{
    CredCommand, DoctorCommand, ExecCommand, InitCommand, ModelsCommand, ReviewCommand,
    SessionCommand,
};
use minicoding_app::cli::{commands, session};
use minicoding_app::telemetry::{self, TelemetryMode};
use minicoding_core::model::{TurnOutcome, UserInput};
use minicoding_core::policy::PermissionMode;
use minicoding_core::runtime::Event;

/// 顶层子命令（除默认运行模式外的独立操作）。
///
/// `session`/`doctor`/`mcp`/`cred`/`memory`/`models` 不构建 `Runtime`，无需 API key。
/// `exec` 构建完整 `Runtime` 但强制非交互（CI 场景）。
/// `serve` / `acp` 委托 HTTP/SSE 或标准 ACP v1 NDJSON stdio server（`serve` feature）。
#[derive(Subcommand, Debug)]
enum Command {
    /// 会话管理（list / delete / prune / export / migrate）。
    #[command(name = "session")]
    Session(SessionCommand),
    /// 非交互批量执行（CI/脚本场景）。
    #[command(name = "exec")]
    Exec(ExecCommand),
    /// 安全自检（沙箱驱动/硬化状态）。
    #[command(name = "doctor")]
    Doctor(DoctorCommand),
    /// MCP server 管理（list/approve/reject/reset，`mcp` feature）。
    #[cfg(feature = "mcp")]
    #[command(name = "mcp")]
    Mcp(McpCommand),
    /// 凭证管理（store/load/delete）。
    #[command(name = "cred")]
    Cred(CredCommand),
    /// 启动 HTTP/SSE server 或 ACP stdio server（`serve` feature）。
    #[cfg(feature = "serve")]
    #[command(name = "serve")]
    Serve(ServeCommand),
    /// 启动标准 ACP v1 NDJSON stdio server（Zed / `JetBrains` 快捷入口，等价于 `serve --acp`）。
    #[cfg(feature = "serve")]
    #[command(name = "acp")]
    Acp(ServeCommand),
    /// 初始化配置向导（探测环境变量 API Key，默认生成 SQLite 配置与 AGENTS.md 骨架）。
    #[command(name = "init")]
    Init(InitCommand),
    /// 独立上下文只读 Code Review Sensor（审查当前工作区或相对基线的 git diff）。
    #[command(name = "review")]
    Review(ReviewCommand),
    /// 记忆管理（list/read/clear）。
    #[command(name = "memory")]
    Memory(minicoding_app::cli::commands::MemoryCommand),
    /// 模型能力与定价目录管理（list / sync，支持从 models.dev 同步至 ~/.minicoding/models.json）。
    #[command(name = "models")]
    Models(ModelsCommand),
}

/// minicoding — 终端 AI Coding 助手
#[derive(Parser, Debug)]
#[command(name = "minicoding", version, about, long_about = None)]
#[allow(clippy::struct_excessive_bools)] // CLI flag 集合，各 bool 语义独立，无需重构为 enum
struct Cli {
    /// 单次提问内容（无 `--session` 时为单次模式；省略则进入交互 REPL）
    prompt: Option<String>,

    /// 进入交互会话模式（多轮 REPL）
    #[arg(long)]
    session: bool,

    /// 恢复指定会话继续对话。
    #[arg(long, value_name = "SESSION_ID")]
    resume: Option<String>,

    /// 回放指定会话，默认禁用副作用工具（C-06）。
    #[arg(long, value_name = "SESSION_ID")]
    replay: Option<String>,

    /// 从指定会话分叉到新会话（原会话不变）。
    #[arg(long, value_name = "SESSION_ID")]
    fork_session: Option<String>,

    /// `--replay` 时显式允许副作用工具（每条仍走权限策略，C-06）。
    #[arg(long)]
    allow_side_effects: bool,

    /// 模型名称（覆盖配置/环境变量）
    #[arg(long, env = "OPENAI_MODEL")]
    model: Option<String>,

    /// LLM provider 协议类型（`openai` / `openai-responses`，覆盖 `config.provider.default`）
    ///
    /// 已统一为纯 `OpenAI` 协议栈：`openai` 走 `/v1/chat/completions` SSE，
    /// `openai-responses` 走 `/v1/responses` SSE；本机 vLLM / LM Studio 等兼容服务请使用
    /// `--provider openai --api-base http://127.0.0.1:8000/v1`（本机环回自动免 Key）。
    #[arg(long)]
    provider: Option<String>,

    /// Provider 自定义显示名（用于日志/metrics，不影响协议分派）
    ///
    /// 连接 `OpenAI` 兼容 API（DeepSeek/Moonshot/vLLM 等）时，设置可读名称使日志
    /// 显示 `provider=deepseek` 而非 `provider=openai`。未设置时回退到 `--provider` 值。
    #[arg(long, env = "MINICODING_PROVIDER_NAME")]
    provider_name: Option<String>,

    /// API base URL（覆盖配置/环境变量）
    #[arg(long, env = "OPENAI_API_BASE")]
    api_base: Option<String>,

    /// API key（建议用环境变量 `OPENAI_API_KEY`）
    #[arg(long, env = "OPENAI_API_KEY")]
    api_key: Option<String>,

    /// 工作目录（默认当前目录）
    #[arg(long, default_value = ".")]
    workdir: String,

    /// 系统 prompt（覆盖默认）
    #[arg(long)]
    system: Option<String>,

    /// 启动时进入 Plan 模式（只读强制 + plan.exit）。
    ///
    /// 等价于 REPL 内执行 `/plan`：副作用工具被硬门拒绝，模型只能探查与规划，
    /// 调 `plan.exit` 后切换到 Default/AcceptEdits 进入执行阶段（见 `design.md` §16）。
    #[arg(long)]
    plan: bool,

    /// 启用详细日志
    #[arg(long, short = 'v')]
    verbose: bool,

    /// 顶层子命令（如 `session list`/`delete`）。出现时跳过 Runtime 构建。
    #[command(subcommand)]
    command: Option<Command>,
}

/// 从 CLI 参数解析会话加载模式（`--resume`/`--replay`/`--fork-session` 互斥）。
fn resolve_session_mode(cli: &Cli) -> Result<SessionLoadMode> {
    let modes: Vec<&str> = [
        cli.resume.as_deref().map(|_| "resume"),
        cli.replay.as_deref().map(|_| "replay"),
        cli.fork_session.as_deref().map(|_| "fork"),
    ]
    .into_iter()
    .flatten()
    .collect();
    if modes.len() > 1 {
        anyhow::bail!("--resume/--replay/--fork-session 互斥，只能指定一个");
    }
    if let Some(id) = &cli.resume {
        return Ok(SessionLoadMode::Resume(id.clone()));
    }
    if let Some(id) = &cli.replay {
        return Ok(SessionLoadMode::Replay {
            id: id.clone(),
            allow_side_effects: cli.allow_side_effects,
        });
    }
    if let Some(id) = &cli.fork_session {
        return Ok(SessionLoadMode::Fork(id.clone()));
    }
    if cli.allow_side_effects {
        anyhow::bail!("--allow-side-effects 仅在 --replay 时有效");
    }
    Ok(SessionLoadMode::None)
}

/// `--resume` 时从快照还原持久化的 `permission_mode`（安全上下文跨重启）。
///
/// 仅 Resume 模式还原：Replay 保持 C-06 默认禁副作用语义、Fork 是新会话，均不
/// 还原。必须在 `init_event_stream` 之后调用——`set_mode` 触发的
/// `PermissionModeChanged` 会追加到事件流，seq 计数器需已初始化。
/// `sandbox_preset` 仅记录诊断日志：CLI 侧 preset 由 builder 进程级决策，
/// 不做热切换（C-22）。无快照（旧会话无事件流/新会话）时静默保持启动默认。
async fn apply_restored_security_context(
    rt: &minicoding_core::runtime::Runtime,
    mode: &SessionLoadMode,
) {
    let SessionLoadMode::Resume(session_id) = mode else {
        return;
    };
    let backend = minicoding_core::config::load_config()
        .map_or(minicoding_store::StorageBundle::default_backend(), |c| {
            c.storage.backend
        });
    let Ok(bundle) = minicoding_store::StorageBundle::open_default(backend) else {
        return;
    };
    let Ok(Some(snapshot)) = bundle.load_snapshot_sync(session_id) else {
        return;
    };
    if let Some(raw) = snapshot.state.permission_mode.as_deref() {
        // 与写入侧同规范：serde `snake_case` 字符串 ↔ `PermissionMode`
        if let Ok(restored) =
            serde_json::from_value::<PermissionMode>(serde_json::Value::String(raw.to_string()))
        {
            rt.plan_controller().set_mode(restored).await;
            tracing::info!(
                session = %session_id,
                mode = ?restored,
                "permission_mode restored from snapshot (--resume)"
            );
        } else {
            tracing::warn!(
                session = %session_id,
                raw,
                "unknown permission_mode in snapshot; keeping startup default"
            );
        }
    }
    if let Some(preset) = snapshot.state.sandbox_preset.as_deref() {
        tracing::info!(
            session = %session_id,
            snapshot_preset = preset,
            "sandbox preset recorded in snapshot (process-level decision, not hot-switched)"
        );
    }
}

/// Event Sourcing 初始化 + 恢复会话历史（交互/单次两分支共用的前置步骤）。
///
/// 返回 `false` 表示初始化失败（已输出 stderr，调用方返回退出码 1）。
async fn init_event_stream_and_history(
    rt: &minicoding_core::runtime::Runtime,
    has_preloaded_session: bool,
) -> bool {
    // Event Sourcing：初始化事件流（新会话持久化 SessionCreated，
    // 恢复会话加载 seq 计数器 + snapshot，见 `design.md` §25.1）。
    // 必须在 `restore_history` 之前调用（`init_event_stream` 设置
    // `durable_seq`/`event_seq`，`restore_history` 不依赖这些字段，
    // 但语义上事件流应先于 turn 初始化）。
    if let Err(e) = rt.init_event_stream().await {
        eprintln!("初始化事件流失败: {e}");
        return false;
    }
    if has_preloaded_session && let Err(e) = rt.restore_history().await {
        eprintln!("恢复会话历史失败: {e}");
        return false;
    }
    true
}

fn main() -> std::process::ExitCode {
    match run_cli() {
        Ok(code) => std::process::ExitCode::from(code),
        Err(e) => {
            eprintln!("错误: {e:?}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn exit_code_u8(code: i32) -> u8 {
    u8::try_from(code).unwrap_or(1)
}

#[allow(clippy::too_many_lines)]
fn run_cli() -> Result<u8> {
    let cli = Cli::parse();

    // 统一遥测初始化（CLI 写 stderr；Serve 写 stderr + 按天轮转 server.log）。
    // 经 `fn main() -> ExitCode` 正常返回，确保 `_otel_guard` / `_lsp_guard` 等 RAII 守卫按逆序完整 Drop。
    let telemetry_mode = match &cli.command {
        #[cfg(feature = "serve")]
        Some(Command::Serve(_)) => TelemetryMode::Server,
        _ => TelemetryMode::Cli,
    };
    let _otel_guard = telemetry::init_tracing(telemetry_mode, cli.verbose);

    // 顶层子命令分派：session/doctor/mcp 不构建 Runtime；exec 构建 Runtime 但非交互。
    match &cli.command {
        Some(Command::Session(sess_cmd)) => {
            commands::run_session_command(sess_cmd).context("session 子命令失败")?;
            return Ok(0);
        }
        Some(Command::Exec(exec_cmd)) => {
            let code = commands::exec::run_exec_command(exec_cmd).context("exec 子命令失败")?;
            return Ok(exit_code_u8(code));
        }
        Some(Command::Doctor(doctor_cmd)) => {
            commands::doctor::run_doctor_command(doctor_cmd);
            return Ok(0);
        }
        #[cfg(feature = "mcp")]
        Some(Command::Mcp(mcp_cmd)) => {
            commands::mcp::run_mcp_command(mcp_cmd, &cli.workdir).context("mcp 子命令失败")?;
            return Ok(0);
        }
        Some(Command::Cred(cred_cmd)) => {
            commands::run_cred_command(cred_cmd).context("cred 子命令失败")?;
            return Ok(0);
        }
        Some(Command::Init(init_cmd)) => {
            commands::run_init_command(init_cmd).context("init 子命令失败")?;
            return Ok(0);
        }
        Some(Command::Review(review_cmd)) => {
            let code = commands::run_review_command(review_cmd).context("review 子命令失败")?;
            return Ok(exit_code_u8(code));
        }
        Some(Command::Memory(mem_cmd)) => {
            commands::run_memory_command(mem_cmd).context("memory 子命令失败")?;
            return Ok(0);
        }
        Some(Command::Models(models_cmd)) => {
            commands::run_models_command(models_cmd).context("models 子命令失败")?;
            return Ok(0);
        }
        #[cfg(feature = "serve")]
        Some(Command::Serve(serve_cmd)) => {
            let runtime = tokio::runtime::Runtime::new()?;
            runtime.block_on(commands::serve::run_serve_command(serve_cmd))?;
            return Ok(0);
        }
        #[cfg(feature = "serve")]
        Some(Command::Acp(serve_cmd)) => {
            let runtime = tokio::runtime::Runtime::new()?;
            runtime.block_on(commands::serve::run_serve_acp_command(serve_cmd))?;
            return Ok(0);
        }
        None => {}
    }

    // 解析会话加载模式（互斥校验）
    let mode = resolve_session_mode(&cli)?;
    let has_preloaded_session = !matches!(mode, SessionLoadMode::None);

    // 分派：`--session` 或无 prompt → 交互 REPL；有 prompt 且无 `--session` → 单次
    let interactive = cli.session || cli.prompt.is_none();

    // Time-to-First-Success：首次在交互终端零配置启动时自动引导执行 30 秒 init 向导，避免直接报缺 Key 退出。
    if interactive && !has_preloaded_session {
        maybe_run_first_launch_init(&cli)?;
    }

    #[cfg(feature = "lsp-client")]
    let _lsp_guard = minicoding_tools::LspClientManager::shutdown_guard();

    // 构建 Runtime（默认沙箱策略 WorkspaceWrite，由 builder 内部注入）
    #[cfg_attr(not(feature = "mcp"), allow(unused_mut))]
    let mut rt = builder::build_runtime(
        cli.provider.as_deref(),
        cli.provider_name.as_deref(),
        cli.api_base.as_deref(),
        cli.api_key.as_deref(),
        cli.model.as_deref(),
        &cli.workdir,
        cli.system.as_deref(),
        &mode,
        None,
        cli.plan,
        None,
    )
    .context(
        "构建 Runtime 失败（首次使用可先运行 `minicoding init` 配置 OpenAI 兼容网关与凭证）",
    )?;

    if cli.plan {
        anstream::eprintln!(
            "\x1b[2m已启动 Plan 模式：副作用工具被硬门拒绝，调 plan.exit 后进入执行阶段\x1b[0m",
        );
    }

    // 运行
    let runtime = tokio::runtime::Runtime::new()?;
    let exit_code = if interactive {
        runtime.block_on(async {
            // Attach MCP tools: load config -> C-24 approval -> connect -> register.
            #[cfg(feature = "mcp")]
            {
                let prompter = minicoding_core::policy::InteractivePrompter::new();
                if let Err(e) = minicoding_app::sdk::mcp_setup::attach_mcp_tools(
                    &mut rt,
                    &camino::Utf8PathBuf::from(&cli.workdir),
                    std::sync::Arc::new(prompter),
                )
                .await
                {
                    eprintln!("MCP 工具注册失败（required server 未满足，fail-closed 中止）: {e}");
                    return 1;
                }
            }
            // Event Sourcing：初始化事件流 + 恢复会话历史（共用前置步骤，
            // 见 `init_event_stream_and_history`；`--resume` 的安全上下文还原
            // 依赖已初始化的 seq 计数器，故置于其后）。
            if !init_event_stream_and_history(&rt, has_preloaded_session).await {
                return 1;
            }
            apply_restored_security_context(&rt, &mode).await;
            let code = session::run_interactive_session(&rt).await;
            rt.root_cancel_token().cancel();
            tokio::task::yield_now().await;
            code
        })
    } else {
        let Some(prompt) = cli.prompt else {
            anyhow::bail!("单次模式缺少 prompt 参数");
        };
        runtime.block_on(async {
            // 单次模式同样接入 MCP 工具（NonInteractivePrompter 遵守 C-24，不阻塞非交互终端）。
            #[cfg(feature = "mcp")]
            {
                let prompter = minicoding_core::policy::NonInteractivePrompter;
                if let Err(e) = minicoding_app::sdk::mcp_setup::attach_mcp_tools(
                    &mut rt,
                    &camino::Utf8PathBuf::from(&cli.workdir),
                    std::sync::Arc::new(prompter),
                )
                .await
                {
                    eprintln!("MCP 工具注册失败（required server 未满足，fail-closed 中止）: {e}");
                    return 1;
                }
            }
            if !init_event_stream_and_history(&rt, has_preloaded_session).await {
                return 1;
            }
            apply_restored_security_context(&rt, &mode).await;
            let code = run_single_turn(&rt, prompt).await;
            rt.root_cancel_token().cancel();
            tokio::task::yield_now().await;
            code
        })
    };

    Ok(exit_code_u8(exit_code))
}

/// 检测是否处于“首次零配置交互启动”场景，若是则自动拉起 30 秒 `init` 向导。
fn maybe_run_first_launch_init(cli: &Cli) -> Result<()> {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() || !std::io::stderr().is_terminal() {
        return Ok(());
    }
    if cli.api_key.is_some() || cli.provider.is_some() || cli.api_base.is_some() {
        return Ok(());
    }
    let has_env_key = ["OPENAI_API_KEY", "DEEPSEEK_API_KEY"]
        .iter()
        .any(|k| std::env::var(k).is_ok_and(|v| !v.trim().is_empty()));
    if has_env_key {
        return Ok(());
    }
    let config_exists = minicoding_core::paths::config_path().is_ok_and(|p| p.exists());
    if config_exists {
        return Ok(());
    }

    eprintln!(
        "检测到首次启动（未发现 ~/.minicoding/config.toml 或 API Key 环境变量），正在启动初始化向导…"
    );
    let init_cmd = commands::InitCommand {
        yes: false,
        force: false,
        no_agents_md: false,
        workdir: cli.workdir.clone(),
    };
    commands::run_init_command(&init_cmd).context("首次启动初始化向导失败")
}

/// 运行单轮对话，流式渲染 token。
///
/// 返回退出码：0 成功，1 错误，130 中断。
async fn run_single_turn(rt: &minicoding_core::runtime::Runtime, prompt: String) -> i32 {
    // 订阅事件总线（在 turn 之前订阅，避免错过早期事件）
    let mut rx = rt.events().subscribe();

    // 后台消费 Token/工具状态事件：正文实时打印到 stdout（保持管道纯净），工具与重试进度打印到 stderr。
    let render_task = tokio::spawn(async move {
        use std::io::Write;
        loop {
            match rx.recv().await {
                Ok(Event::Token(text)) => {
                    let stdout = std::io::stdout();
                    let mut lock = stdout.lock();
                    let _ = write!(lock, "{text}");
                    let _ = lock.flush();
                }
                Ok(Event::ToolCallStarted { tool, .. }) => {
                    eprintln!("\n[工具调用: {tool}]");
                }
                Ok(Event::ToolCallFinished { result, .. }) => {
                    if result.is_error {
                        eprintln!("[工具失败]");
                    } else {
                        eprintln!("[工具完成]");
                    }
                }
                Ok(Event::LlmRetrying {
                    attempt,
                    max_retries,
                    delay_ms,
                    reason,
                }) => {
                    let secs = delay_ms.div_ceil(1000).max(1);
                    eprintln!(
                        "\n[限流/重试] {secs}s 后进行第 {attempt}/{max_retries} 次自动重试（{reason}）"
                    );
                }
                Ok(Event::TurnEnd { .. })
                | Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                    break;
                }
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
            }
        }
    });

    // 优雅捕获 Ctrl-C 触发协作取消（与交互模式对齐，确保悬空工具回填与 RAII 守卫完整收尾）。
    let cancel_token = rt.cancel_token();
    let ctrl_c_task = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            cancel_token.cancel();
        }
    });

    // 执行 turn（产生事件 → 后台渲染）
    let user_input = UserInput::from_text(prompt);
    let result = rt.run_turn(user_input).await;

    ctrl_c_task.abort();
    let _ = tokio::time::timeout(std::time::Duration::from_millis(200), render_task).await;

    match result {
        Ok(TurnOutcome::Finished(msg)) => {
            if !msg.text().is_empty() {
                println!();
            }
            0
        }
        Ok(TurnOutcome::Interrupted(_)) => 130,
        Ok(TurnOutcome::Failed(e)) => {
            eprintln!("错误: {e}");
            1
        }
        Err(e) => {
            eprintln!("运行时错误: {e}");
            1
        }
    }
}
