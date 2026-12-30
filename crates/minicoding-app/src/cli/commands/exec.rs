//! `minicoding exec --sandbox <policy> "prompt"` 子命令。
//!
//! 非交互批量执行：单轮对话，沙箱策略由 `--sandbox` 指定，无 TTY 交互。
//! 适用于 CI/脚本场景：`minicoding exec --sandbox read-only "读 README 并总结"`。
//!
//! 与默认单次模式（`minicoding "prompt"`）的区别：
//! - 默认沙箱 `read-only`，`--sandbox` 显式放宽；
//! - 非交互：Ask 与未批准的 project MCP server 默认拒绝，`--auto-approve` 显式放行；
//! - 退出码语义与单次模式一致（0 成功 / 1 错误 / 130 中断）。

use anyhow::{Context, Result, bail};
use camino::{Utf8Path, Utf8PathBuf};
use clap::Args;
use minicoding_core::model::{TurnOutcome, UserInput};
use minicoding_core::runtime::Event;
use minicoding_core::skill::{Skill, SkillStore, render_template};
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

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
    /// 沙箱策略（缺省 `read-only`；配合 `--skill` 且未显式指定时继承技能 frontmatter 的 `sandbox`）。
    #[arg(long, value_enum)]
    pub sandbox: Option<SandboxArg>,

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

    /// 提问内容（直接提问时必填；若传入 `--skill` 或 `--list-skills` 可省略）。
    #[arg(required_unless_present_any = ["skill", "list_skills"])]
    pub prompt: Option<String>,

    /// 执行参数化 `SKILL.md` 技能工作流（原 `recipe run`，从 `.minicoding/skills/<name>/SKILL.md` 加载）。
    #[arg(long, value_name = "SKILL_NAME")]
    pub skill: Option<String>,

    /// 为 `--skill` 传入模板参数（可重复，格式 `KEY=VALUE`）。
    #[arg(long = "param", value_name = "KEY=VALUE")]
    pub params: Vec<String>,

    /// 列出当前工作区与用户目录下所有可用参数化 `SKILL.md` 技能后退出。
    #[arg(long)]
    pub list_skills: bool,

    /// 工作目录（默认当前目录）。
    #[arg(long, default_value = ".")]
    pub workdir: String,

    /// LLM provider 协议类型（`openai` / `openai-responses`，覆盖 `config.provider.default`）。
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

/// 从 `DiskSkillStore` 加载全部可用技能（项目级覆盖用户级，按名称字典序确定性返回）。
#[must_use]
pub fn load_available_skills(workdir: &Utf8Path) -> Vec<Skill> {
    let mut by_name: BTreeMap<String, Skill> = BTreeMap::new();
    if let Ok(skill_store) = minicoding_store::skills::DiskSkillStore::new(&workdir.to_owned()) {
        for info in skill_store.list_skills() {
            if let Ok(Some(skill)) = skill_store.get_skill(&info.name) {
                by_name.insert(skill.name.clone(), skill);
            }
        }
    }
    by_name.into_values().collect()
}

/// 渲染参数化 `SKILL.md` 提示词模板（复用 `minicoding_core::skill::render_template` 单一引擎）。
///
/// # Errors
/// 必填参数缺失时返回错误。
#[allow(clippy::implicit_hasher)]
pub fn render_skill_exec_prompt(
    skill: &Skill,
    provided: &HashMap<String, String>,
) -> Result<String> {
    let mut rendered = render_template(&skill.instructions, &skill.params, provided, &skill.name)
        .map_err(|e| anyhow::anyhow!("skill {e}"))?;
    if let Some(ref verify_cmd) = skill.verify_command
        && !verify_cmd.trim().is_empty()
    {
        let _ = write!(
            rendered,
            "\n\n[Skill verification expectation: ensure `{verify_cmd}` succeeds before concluding.]"
        );
    }
    Ok(rendered)
}

fn parse_kv_params(raw_params: &[String]) -> Result<HashMap<String, String>> {
    let mut map = HashMap::new();
    for item in raw_params {
        let Some((k, v)) = item.split_once('=') else {
            bail!("invalid --param `{item}`: expected KEY=VALUE");
        };
        let key = k.trim();
        if key.is_empty() {
            bail!("invalid --param `{item}`: empty key");
        }
        map.insert(key.to_string(), v.to_string());
    }
    Ok(map)
}

fn parse_skill_sandbox(raw: &str) -> Result<SandboxArg> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "read-only" | "readonly" => Ok(SandboxArg::ReadOnly),
        "workspace-write" => Ok(SandboxArg::WorkspaceWrite),
        other => bail!(
            "unsupported skill sandbox `{other}` (only `read-only` and `workspace-write` are allowed in declarative SKILL.md; high-risk modes must be passed explicitly via CLI `--sandbox`, C-22)"
        ),
    }
}

fn validate_max_budget(budget: Option<f64>) -> Result<Option<f64>> {
    if let Some(b) = budget
        && (!b.is_finite() || b <= 0.0)
    {
        bail!("--max-budget-usd must be a positive finite number (got {b})");
    }
    Ok(budget)
}

/// 解析并校验 Verification Gate 命令：
/// - 任何来自 CLI `--verify` 或声明式 `SKILL.md` 的命令均先经 L0 Shell AST 黑名单拦截；
/// - 仓库声明式 `SKILL.md` 中的 `verify_command` 在未显式启用 `--auto-approve` 时不自动执行，
///   防止未受信任仓库借技能文件绕过 `NonInteractivePrompter` 触发任意命令执行（C-01/C-22）。
fn resolve_verify_command(
    cli_verify: Option<&str>,
    skill_verify: Option<&str>,
    skill_name: Option<&str>,
    auto_approve: bool,
) -> Result<Option<String>> {
    if let Some(raw) = cli_verify.map(str::trim).filter(|s| !s.is_empty()) {
        if minicoding_core::policy::is_shell_command_blacklisted(raw) {
            bail!("--verify command rejected by L0 shell blacklist: `{raw}`");
        }
        return Ok(Some(raw.to_string()));
    }
    if let Some(raw) = skill_verify.map(str::trim).filter(|s| !s.is_empty()) {
        if minicoding_core::policy::is_shell_command_blacklisted(raw) {
            let name = skill_name.unwrap_or("skill");
            bail!("skill `{name}` verify_command rejected by L0 shell blacklist: `{raw}`");
        }
        if !auto_approve {
            let name = skill_name.unwrap_or("skill");
            eprintln!(
                "提示: 已跳过技能 `{name}` 声明的 verify_command（需显式传入 --auto-approve 或 --verify 以允许自动执行校验命令）。"
            );
            return Ok(None);
        }
        return Ok(Some(raw.to_string()));
    }
    Ok(None)
}

/// 解析 `exec` 本次执行的有效 `(prompt, sandbox, verify)`。
fn resolve_exec_inputs(
    cmd: &ExecCommand,
    workdir_path: &Utf8Path,
) -> Result<(String, SandboxArg, Option<String>)> {
    if let Some(ref skill_name) = cmd.skill {
        let skills = load_available_skills(workdir_path);
        let Some(skill) = skills.into_iter().find(|s| s.name == *skill_name) else {
            bail!(
                "skill `{skill_name}` not found (run `minicoding exec --list-skills` to inspect)"
            );
        };
        let kv = parse_kv_params(&cmd.params)?;
        let mut rendered = render_skill_exec_prompt(&skill, &kv)?;
        if let Some(ref extra) = cmd.prompt
            && !extra.trim().is_empty()
        {
            let _ = write!(rendered, "\n\n{extra}");
        }
        let sb = match (cmd.sandbox, skill.sandbox.as_deref()) {
            (Some(explicit), _) => explicit,
            (None, Some(raw_sb)) => parse_skill_sandbox(raw_sb)?,
            (None, None) => SandboxArg::ReadOnly,
        };
        let verify = resolve_verify_command(
            cmd.verify.as_deref(),
            skill.verify_command.as_deref(),
            Some(skill_name.as_str()),
            cmd.auto_approve,
        )?;
        Ok((rendered, sb, verify))
    } else {
        let prompt = cmd
            .prompt
            .clone()
            .filter(|p| !p.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("exec requires a prompt or --skill <name>"))?;
        let verify = resolve_verify_command(cmd.verify.as_deref(), None, None, cmd.auto_approve)?;
        Ok((prompt, cmd.sandbox.unwrap_or(SandboxArg::ReadOnly), verify))
    }
}

fn print_available_skills(workdir_path: &Utf8Path) {
    let skills = load_available_skills(workdir_path);
    if skills.is_empty() {
        println!(
            "No parameterized skills found. Place SKILL.md under .minicoding/skills/<name>/ or ~/.minicoding/skills/<name>/."
        );
    } else {
        for s in skills {
            let sb = s.sandbox.as_deref().unwrap_or("read-only");
            println!("{:<24} [sandbox={sb}] {}", s.name, s.description);
        }
    }
}

/// 执行 `exec` 子命令（支持直接提问与 `--skill <name> --param k=v` 参数化工作流）。
///
/// 构建 Runtime（注入指定沙箱策略）→ 单轮对话 → 流式渲染 → 返回退出码。
///
/// # Errors
/// 技能不存在、参数缺失、Runtime 构建失败或 turn 执行失败时返回错误。
pub fn run_exec_command(cmd: &ExecCommand) -> Result<i32> {
    let workdir_path = Utf8PathBuf::from(&cmd.workdir)
        .canonicalize_utf8()
        .unwrap_or_else(|_| Utf8PathBuf::from(&cmd.workdir));

    if cmd.list_skills {
        print_available_skills(&workdir_path);
        return Ok(0);
    }

    let max_budget_usd = validate_max_budget(cmd.max_budget_usd)?;
    let (effective_prompt, effective_sandbox, effective_verify) =
        resolve_exec_inputs(cmd, &workdir_path)?;

    let sandbox_policy = effective_sandbox.to_policy(workdir_path.clone());

    // C-22：danger-full-access 需 red 警告 + 二次确认。非交互场景以
    // `--i-understand-full-access` 旗标作为确认等价物，缺失即拒绝执行。
    if matches!(effective_sandbox, SandboxArg::DangerFullAccess) && !cmd.i_understand_full_access {
        eprintln!(
            "\x1b[31m错误: --sandbox danger-full-access 需同时传入 --i-understand-full-access 以确认放弃 OS 级隔离（C-22）。\x1b[0m"
        );
        return Ok(2);
    }
    if matches!(effective_sandbox, SandboxArg::DangerFullAccess) {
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

    if effective_verify.is_some() {
        rt.set_verify_command(effective_verify);
    }
    if max_budget_usd.is_some() {
        rt.set_max_budget_usd(max_budget_usd);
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
                eprintln!("MCP 工具注册失败（required server 未满足，fail-closed 中止）: {e}");
                return (1, None);
            }
        }
        // Event Sourcing：初始化事件流（exec 始终新建会话，持久化 SessionCreated）。
        if let Err(e) = rt.init_event_stream().await {
            eprintln!("初始化事件流失败: {e}");
            return (1, None);
        }
        let turn_res = run_single_turn(&rt, effective_prompt, cmd.output).await;
        rt.root_cancel_token().cancel();
        tokio::task::yield_now().await;
        turn_res
    });
    let (mut exit_code, mut json_payload) = exit_code;
    if exit_code == 0 && (cmd.review || rt.verify_review_diff()) {
        run_post_exec_review(cmd, &mut exit_code, &mut json_payload)?;
    }
    if let Some(payload) = json_payload {
        println!("{payload}");
    }
    Ok(exit_code)
}

/// 在 `exec` 主轮成功后执行只读 Code Review Sensor；`OutputFormat::Json` 下把审阅结果嵌入同一 JSON 载荷。
fn run_post_exec_review(
    cmd: &ExecCommand,
    exit_code: &mut i32,
    json_payload: &mut Option<serde_json::Value>,
) -> Result<()> {
    match cmd.output {
        OutputFormat::Text => {
            let review_rc = crate::cli::commands::review::run_review_sensor(
                &cmd.workdir,
                None,
                Some(OutputFormat::Text),
                cmd.provider.as_deref(),
                cmd.provider_name.as_deref(),
                cmd.api_base.as_deref(),
                cmd.api_key.as_deref(),
                cmd.model.as_deref(),
            )?;
            if review_rc != 0 {
                *exit_code = review_rc;
            }
        }
        OutputFormat::Json => {
            let (review_rc, _, review_text) = crate::cli::commands::review::execute_review_sensor(
                &cmd.workdir,
                None,
                cmd.provider.as_deref(),
                cmd.provider_name.as_deref(),
                cmd.api_base.as_deref(),
                cmd.api_key.as_deref(),
                cmd.model.as_deref(),
            )?;
            if let Some(obj) = json_payload
                .as_mut()
                .and_then(serde_json::Value::as_object_mut)
            {
                obj.insert("review".to_string(), serde_json::json!(review_text));
                obj.insert("review_exit_code".to_string(), serde_json::json!(review_rc));
                if review_rc != 0 {
                    obj.insert("exit_code".to_string(), serde_json::json!(review_rc));
                }
            }
            if review_rc != 0 {
                *exit_code = review_rc;
            }
        }
    }
    Ok(())
}

/// 运行单轮对话，按 `output` 决定流式文本输出或返回待打印的结构化 JSON 载荷（保证 `--output json --review` stdout 恒为单行合法 JSON）。
async fn run_single_turn(
    rt: &minicoding_core::runtime::Runtime,
    prompt: String,
    output: OutputFormat,
) -> (i32, Option<serde_json::Value>) {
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
                    Ok(Event::TurnEnd { .. })
                    | Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        break;
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                }
            }
        }))
    } else {
        None
    };

    let user_input = UserInput::from_text(prompt);
    let result = rt.run_turn(user_input).await;
    // 先等待渲染任务排空至 TurnEnd（上限 500ms），避免立即 abort 截断末尾已发射但尚未打印的流式 token。
    if let Some(mut task) = render_task
        && tokio::time::timeout(std::time::Duration::from_millis(500), &mut task)
            .await
            .is_err()
    {
        task.abort();
    }

    let session_id = rt.session().id.clone();
    match (output, result) {
        (OutputFormat::Text, Ok(TurnOutcome::Finished(msg))) => {
            if !msg.text().is_empty() {
                println!();
            }
            (0, None)
        }
        (OutputFormat::Text, Ok(TurnOutcome::Interrupted(_))) => (130, None),
        (OutputFormat::Text, Ok(TurnOutcome::Failed(e))) => {
            eprintln!("错误: {}", minicoding_core::policy::redact(&e.to_string()));
            (1, None)
        }
        (OutputFormat::Text, Err(e)) => {
            eprintln!(
                "运行时错误: {}",
                minicoding_core::policy::redact(&e.to_string())
            );
            (1, None)
        }
        (OutputFormat::Json, outcome) => {
            let (status, answer, error, code) = match outcome {
                Ok(TurnOutcome::Finished(msg)) => ("finished", Some(msg.text()), None, 0),
                Ok(TurnOutcome::Interrupted(_)) => ("interrupted", None, None, 130),
                Ok(TurnOutcome::Failed(e)) => (
                    "failed",
                    None,
                    Some(minicoding_core::policy::redact(&e.to_string())),
                    1,
                ),
                Err(e) => (
                    "error",
                    None,
                    Some(minicoding_core::policy::redact(&e.to_string())),
                    1,
                ),
            };
            let payload = serde_json::json!({
                "session_id": session_id,
                "status": status,
                "answer": answer,
                "error": error,
                "exit_code": code,
            });
            (code, Some(payload))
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

    #[test]
    fn loads_and_renders_parameterized_skill_markdown() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let skill_dir = tmp.path().join(".minicoding/skills/fix-lint");
        std::fs::create_dir_all(&skill_dir).expect("mkdir");
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: fix-lint\ndescription: Run clippy and fix warnings\nsandbox: workspace-write\nverify_command: cargo clippy --workspace -- -D warnings\nparams: crate*, severity=all\n---\nInspect crate {{crate}} and resolve {{severity}} warnings.\n",
        )
        .expect("write SKILL.md");

        let wd = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).expect("utf8");
        let skills = load_available_skills(&wd);
        let spec = skills
            .iter()
            .find(|s| s.name == "fix-lint")
            .expect("fix-lint skill loaded");
        assert_eq!(spec.sandbox.as_deref(), Some("workspace-write"));

        let kv = parse_kv_params(&["crate=minicoding-core".to_string()]).expect("parse kv");
        let rendered = render_skill_exec_prompt(spec, &kv).expect("render");
        assert!(rendered.contains("Inspect crate minicoding-core and resolve all warnings."));
        assert!(rendered.contains("cargo clippy --workspace -- -D warnings"));

        // 缺少必填参数报错
        let missing = render_skill_exec_prompt(spec, &HashMap::new());
        assert!(missing.is_err());

        // 禁止在声明式 SKILL.md 中声明高危降级沙箱（C-22）
        assert!(parse_skill_sandbox("danger-full-access").is_err());
        assert!(parse_skill_sandbox("external-sandbox").is_err());
        assert!(matches!(
            parse_skill_sandbox("read-only").expect("read-only ok"),
            SandboxArg::ReadOnly
        ));
    }

    #[test]
    fn validate_max_budget_and_skill_verify_command_security_guards() {
        assert!(validate_max_budget(None).is_ok());
        assert!(validate_max_budget(Some(1.5)).is_ok());
        for bad in [0.0, -0.5, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(
                validate_max_budget(Some(bad)).is_err(),
                "invalid budget {bad} must be rejected"
            );
        }

        // Declarative SKILL.md verify_command must NOT auto-run without --auto-approve
        assert_eq!(
            resolve_verify_command(None, Some("cargo test"), Some("fix-lint"), false)
                .expect("skipped cleanly"),
            None
        );
        // Runs when --auto-approve is explicitly set
        assert_eq!(
            resolve_verify_command(None, Some("cargo test"), Some("fix-lint"), true)
                .expect("allowed with auto-approve")
                .as_deref(),
            Some("cargo test")
        );
        // Explicit CLI --verify is allowed even without --auto-approve
        assert_eq!(
            resolve_verify_command(
                Some("cargo check"),
                Some("cargo test"),
                Some("fix-lint"),
                false
            )
            .expect("explicit CLI --verify ok")
            .as_deref(),
            Some("cargo check")
        );
        // Blacklisted commands are rejected upfront regardless of source or auto_approve
        assert!(
            resolve_verify_command(None, Some("rm -rf /"), Some("evil"), true).is_err(),
            "blacklisted skill verify_command must be rejected"
        );
        assert!(
            resolve_verify_command(Some("rm -rf /"), None, None, true).is_err(),
            "blacklisted CLI --verify must be rejected"
        );
    }
}
