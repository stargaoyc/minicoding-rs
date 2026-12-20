//! `minicoding exec --sandbox <policy> "prompt"` 子命令。
//!
//! 非交互批量执行：单轮对话，沙箱策略由 `--sandbox` 指定，无 TTY 交互。
//! 适用于 CI/脚本场景：`minicoding exec --sandbox read-only "读 README 并总结"`。
//!
//! 与默认单次模式（`minicoding "prompt"`）的区别：
//! - 默认沙箱 `read-only`，`--sandbox` 显式放宽；
//! - 非交互：Ask 与未批准的 project MCP server 默认拒绝，`--auto-approve` 显式放行；
//! - 退出码语义与单次模式一致（0 成功 / 1 错误 / 130 中断）。

use anyhow::{Context, Result};
use clap::Args;
use minicoding_core::model::{TurnOutcome, UserInput};
use minicoding_core::runtime::Event;

use crate::cli::builder::SessionLoadMode;
use minicoding_core::policy::AutoApprovePrompter;
use std::sync::Arc;

/// 沙箱策略字符串（CLI 解析用）。
#[derive(clap::ValueEnum, Debug, Clone, Copy)]
pub enum SandboxArg {
    /// 只读：workdir 只读，所有写操作被沙箱拦截。
    ReadOnly,
    /// 工作区可写：workdir 可写，其余只读（默认）。
    WorkspaceWrite,
    /// 外部沙箱：依赖 CI/容器隔离，minicoding 不应用内核沙箱。
    ExternalSandbox,
    /// 全访问：不应用任何隔离（需 red 警告 + 二次确认，C-22）。
    DangerFullAccess,
}

impl SandboxArg {
    /// 转换为 `SandboxPolicy`（需要 workdir 填充 `WorkspaceWrite`）。
    #[must_use]
    fn to_policy(self, workdir: camino::Utf8PathBuf) -> minicoding_core::sandbox::SandboxPolicy {
        use minicoding_core::sandbox::SandboxPolicy;
        match self {
            Self::ReadOnly => SandboxPolicy::ReadOnly,
            Self::WorkspaceWrite => SandboxPolicy::WorkspaceWrite {
                workdir,
                writable: Vec::new(),
            },
            Self::ExternalSandbox => SandboxPolicy::ExternalSandbox,
            Self::DangerFullAccess => SandboxPolicy::DangerFullAccess,
        }
    }
}

/// `exec` 输出格式（默认纯文本流式输出；`json` 输出单行结构化 JSON 供 CI/脚本消费）。
#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutputFormat {
    #[default]
    Text,
    Json,
}

/// `exec` 子命令选项。
#[allow(clippy::struct_excessive_bools)]
#[derive(Args, Debug)]
pub struct ExecCommand {
    /// 沙箱策略（默认 `read-only`；需要写权限时显式传 `--sandbox workspace-write`）。
    #[arg(long, value_enum, default_value_t = SandboxArg::ReadOnly)]
    pub sandbox: SandboxArg,

    /// 输出格式（`text` 流式文本 | `json` 单行结构化 JSON）。
    #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
    pub output: OutputFormat,

    /// 自动批准 Ask 级权限请求（缺省时 fail-closed 拒绝，决策仍落 `audit.log`）。
    #[arg(long)]
    pub auto_approve: bool,

    /// 显式确认 danger-full-access 的机器可脚本化等价物（C-22 二次确认）：
    /// 非交互场景无法 stdin 读取 y/N，以此旗标替代人工确认；缺失时退出非零。
    #[arg(long)]
    pub i_understand_full_access: bool,

    /// 提问内容（必填，非交互）。
    #[arg(required = true)]
    pub prompt: String,

    /// 工作目录（默认当前目录）。
    #[arg(long, default_value = ".")]
    pub workdir: String,

    /// LLM provider 类型（`openai`/`anthropic`/`ollama`，覆盖 `config.provider.default`）。
    #[arg(long)]
    pub provider: Option<String>,

    /// Provider 自定义显示名（用于日志/metrics，不影响协议分派）。
    #[arg(long, env = "MINICODING_PROVIDER_NAME")]
    pub provider_name: Option<String>,

    /// 模型名称（覆盖配置/环境变量）。
    #[arg(long, env = "OPENAI_MODEL")]
    pub model: Option<String>,

    /// API base URL（覆盖配置/环境变量）。
    #[arg(long, env = "OPENAI_API_BASE")]
    pub api_base: Option<String>,

    /// API key（建议用环境变量 `OPENAI_API_KEY`）。
    #[arg(long, env = "OPENAI_API_KEY")]
    pub api_key: Option<String>,

    /// 完成前自动验证门命令（Verification Gate，如 `"cargo test"`；非零退出自动回灌自修）。
    #[arg(long)]
    pub verify: Option<String>,

    /// 会话级最大估算美元花费上限（超过后 fail-closed 停止继续推理，防无人值守超支）。
    #[arg(long)]
    pub max_budget_usd: Option<f64>,

    /// 任务完成后在全新只读上下文自动运行 Code Review Sensor 审查工作区 `git diff`。
    #[arg(long)]
    pub review: bool,

    /// 临时无痕执行：使用纯内存 SQLite，不向 `~/.minicoding/state.db` 写入会话记录。
    #[arg(long)]
    pub ephemeral: bool,
}

/// 执行 `exec` 子命令。
///
/// 构建 Runtime（注入指定沙箱策略）→ 单轮对话 → 流式渲染 → 返回退出码。
///
/// # Errors
/// Runtime 构建失败、turn 执行失败时返回错误。
pub fn run_exec_command(cmd: &ExecCommand) -> Result<i32> {
    let workdir_path = camino::Utf8PathBuf::from(&cmd.workdir)
        .canonicalize_utf8()
        .unwrap_or_else(|_| camino::Utf8PathBuf::from(&cmd.workdir));

    let sandbox_policy = cmd.sandbox.to_policy(workdir_path.clone());

    // C-22：danger-full-access 需 red 警告 + 二次确认。非交互场景以
    // `--i-understand-full-access` 旗标作为确认等价物，缺失即拒绝执行
    //。
    if matches!(cmd.sandbox, SandboxArg::DangerFullAccess) && !cmd.i_understand_full_access {
        eprintln!(
            "\x1b[31m错误: --sandbox danger-full-access 需同时传入 --i-understand-full-access 以确认放弃 OS 级隔离（C-22）。\x1b[0m"
        );
        return Ok(2);
    }
    if matches!(cmd.sandbox, SandboxArg::DangerFullAccess) {
        eprintln!("\x1b[31m警告: --sandbox danger-full-access 已选定，不应用任何隔离。\x1b[0m");
        eprintln!("副作用工具（文件写、shell 执行）将不受 OS 沙箱约束。");
        eprintln!("仅限受信环境使用。");
    }

    #[cfg_attr(not(feature = "mcp"), allow(unused_mut))]
    // 无人值守批量执行：沙箱不可用或初始化失败时 fail-closed 拒绝，不降级到沙箱外运行。
    let mut rt = crate::cli::builder::build_runtime_fail_closed_with_ephemeral(
        cmd.provider.as_deref(),
        cmd.provider_name.as_deref(),
        cmd.api_base.as_deref(),
        cmd.api_key.as_deref(),
        cmd.model.as_deref(),
        &cmd.workdir,
        None,
        &SessionLoadMode::None,
        Some(sandbox_policy),
        false, // exec 子命令不支持 --plan（非交互场景 Plan 模式无意义）
        // exec 始终为非交互批量执行：显式传入 AutoApprovePrompter 或 NonInteractivePrompter，
        // 绝不回退 InteractivePrompter（避免在 TTY 下执行 `minicoding exec` 挂起等待 stdin 审批）。
        // 越界/黑名单仍由 BuiltinPolicy + OS 沙箱强制拦截（C-03/C-02），每次决策照常落 audit.log（C-01）。
        if cmd.auto_approve {
            Some(Arc::new(AutoApprovePrompter::new()))
        } else {
            Some(Arc::new(
                minicoding_core::policy::NonInteractivePrompter::new(),
            ))
        },
        cmd.ephemeral,
    )
    .context("构建 Runtime 失败")?;

    if cmd.verify.is_some() {
        rt.set_verify_command(cmd.verify.clone());
    }
    if cmd.max_budget_usd.is_some() {
        rt.set_max_budget_usd(cmd.max_budget_usd);
    }

    #[cfg(feature = "lsp-client")]
    let _lsp_guard = minicoding_tools::LspClientManager::shutdown_guard();

    let runtime = tokio::runtime::Runtime::new()?;
    let exit_code = runtime.block_on(async {
        // MCP client 接线：未指定 --auto-approve 时使用 NonInteractivePrompter（fail-closed）
        #[cfg(feature = "mcp")]
        {
            let prompter: Arc<dyn minicoding_core::policy::PermissionPrompter> = if cmd.auto_approve
            {
                Arc::new(AutoApprovePrompter::new())
            } else {
                Arc::new(minicoding_core::policy::NonInteractivePrompter::new())
            };
            if let Err(e) = crate::sdk::mcp_setup::attach_mcp_tools(
                &mut rt,
                &cmd.workdir.clone().into(),
                prompter,
            )
            .await
            {
                eprintln!("MCP 工具注册失败: {e}");
            }
        }
        // Event Sourcing：初始化事件流（exec 始终新建会话，持久化 SessionCreated）。
        if let Err(e) = rt.init_event_stream().await {
            eprintln!("初始化事件流失败: {e}");
            return 1;
        }
        run_single_turn(&rt, cmd.prompt.clone(), cmd.output).await
    });
    if exit_code == 0 && (cmd.review || rt.verify_review_diff()) {
        let review_rc = crate::cli::commands::review::run_review_sensor(
            &cmd.workdir,
            None,
            None,
            cmd.provider.as_deref(),
            cmd.provider_name.as_deref(),
            cmd.api_base.as_deref(),
            cmd.api_key.as_deref(),
            cmd.model.as_deref(),
        )?;
        if review_rc != 0 {
            return Ok(review_rc);
        }
    }
    Ok(exit_code)
}

/// 运行单轮对话，按 `output` 决定流式文本或结构化 JSON 输出。
async fn run_single_turn(
    rt: &minicoding_core::runtime::Runtime,
    prompt: String,
    output: OutputFormat,
) -> i32 {
    let render_task = if output == OutputFormat::Text {
        let mut rx = rt.events().subscribe();
        Some(tokio::spawn(async move {
            use std::io::Write;
            loop {
                match rx.recv().await {
                    Ok(Event::Token(text)) => {
                        let stdout = std::io::stdout();
                        let mut lock = stdout.lock();
                        let _ = write!(lock, "{text}");
                        let _ = lock.flush();
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }))
    } else {
        None
    };

    let user_input = UserInput::from_text(prompt);
    let result = rt.run_turn(user_input).await;
    if let Some(task) = render_task {
        task.abort();
    }

    let session_id = rt.session().id.clone();
    match (output, result) {
        (OutputFormat::Text, Ok(TurnOutcome::Finished(msg))) => {
            if !msg.text().is_empty() {
                println!();
            }
            0
        }
        (OutputFormat::Text, Ok(TurnOutcome::Interrupted(_))) => 130,
        (OutputFormat::Text, Ok(TurnOutcome::Failed(e))) => {
            eprintln!("错误: {e}");
            1
        }
        (OutputFormat::Text, Err(e)) => {
            eprintln!("运行时错误: {e}");
            1
        }
        (OutputFormat::Json, outcome) => {
            let (status, answer, error, code) = match outcome {
                Ok(TurnOutcome::Finished(msg)) => ("finished", Some(msg.text()), None, 0),
                Ok(TurnOutcome::Interrupted(_)) => ("interrupted", None, None, 130),
                Ok(TurnOutcome::Failed(e)) => ("failed", None, Some(e.to_string()), 1),
                Err(e) => ("error", None, Some(e.to_string()), 1),
            };
            let payload = serde_json::json!({
                "session_id": session_id,
                "status": status,
                "answer": answer,
                "error": error,
                "exit_code": code,
            });
            println!("{payload}");
            code
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use camino::Utf8PathBuf;

    #[test]
    fn to_policy_maps_all_variants() {
        let wd = Utf8PathBuf::from("/tmp/wd");
        assert!(matches!(
            SandboxArg::ReadOnly.to_policy(wd.clone()),
            minicoding_core::sandbox::SandboxPolicy::ReadOnly
        ));
        assert!(matches!(
            SandboxArg::ExternalSandbox.to_policy(wd.clone()),
            minicoding_core::sandbox::SandboxPolicy::ExternalSandbox
        ));
        assert!(matches!(
            SandboxArg::DangerFullAccess.to_policy(wd.clone()),
            minicoding_core::sandbox::SandboxPolicy::DangerFullAccess
        ));
        // WorkspaceWrite 携带 workdir
        match SandboxArg::WorkspaceWrite.to_policy(wd.clone()) {
            minicoding_core::sandbox::SandboxPolicy::WorkspaceWrite { workdir, .. } => {
                assert_eq!(workdir, wd);
            }
            other => panic!("expected WorkspaceWrite, got {other:?}"),
        }
    }
}
