//! 30 秒开箱引导向导（`minicoding init [--yes]`，RFC-0004 Track 4）。
//!
//! 解决新用户首次上手配置摩擦力过高的问题：
//! 1. 自动探测环境变量中的 API Key（`OPENAI_API_KEY` / `DEEPSEEK_API_KEY`）
//!    或本机 Ollama `OpenAI` 兼容服务（`http://localhost:11434/v1`）；
//! 2. 以 `0600` 权限生成 `~/.minicoding/config.toml`（严守 C-04：只写 `env:VAR` 引用或存系统 Keyring，
//!    绝不落明文密钥；默认开启 `[storage] backend = "sqlite"` 与正交 V2 压缩参数；不硬编码过时模型名）；
//! 3. 可选在当前工作区生成 `AGENTS.md` 项目约束骨架（已有文件绝不覆盖，除非显式 `--force`）。

use anyhow::{Context, Result};
use camino::{Utf8Path, Utf8PathBuf};
use clap::Args;
use minicoding_core::paths;
use minicoding_core::util::fs_private::write_private;
use minicoding_providers::is_loopback_api_base;
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

/// 本地 Ollama `OpenAI` 兼容端点地址（通过 `default = "openai"` 统一接入，无需独立协议实现）。
const OLLAMA_OPENAI_API_BASE: &str = "http://localhost:11434/v1";

/// `minicoding init` 子命令选项。
#[derive(Args, Debug)]
pub struct InitCommand {
    /// 非交互快速初始化（自动采用探测结果，无需终端确认）。
    #[arg(long, short = 'y')]
    pub yes: bool,

    /// 强制覆写已存在的 `config.toml`（默认保护已有配置）。
    #[arg(long)]
    pub force: bool,

    /// 跳过在工作区生成 `AGENTS.md` 骨架。
    #[arg(long)]
    pub no_agents_md: bool,

    /// 目标项目工作目录（默认当前目录）。
    #[arg(long, default_value = ".")]
    pub workdir: String,
}

/// 自动探测到的 Provider 默认配置建议。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedProvider {
    pub default_kind: &'static str,
    pub name: Option<&'static str>,
    pub api_base: &'static str,
    pub api_key_ref: &'static str,
    pub model: &'static str,
    pub reason: &'static str,
}

/// 按优先级自动探测当前宿主机可用的 `OpenAI` 兼容端点（纯探测，不外泄凭证，不硬编码过时模型名）。
#[must_use]
pub fn detect_provider_from_env_with<F>(env_lookup: F, ollama_reachable: bool) -> DetectedProvider
where
    F: Fn(&str) -> Option<String>,
{
    if env_lookup("OPENAI_API_KEY").is_some_and(|v| !v.trim().is_empty()) {
        return DetectedProvider {
            default_kind: "openai",
            name: None,
            api_base: "https://api.openai.com/v1",
            api_key_ref: "env:OPENAI_API_KEY",
            model: "",
            reason: "detected OPENAI_API_KEY in environment",
        };
    }
    if env_lookup("DEEPSEEK_API_KEY").is_some_and(|v| !v.trim().is_empty()) {
        return DetectedProvider {
            default_kind: "openai",
            name: Some("deepseek"),
            api_base: "https://api.deepseek.com/v1",
            api_key_ref: "env:DEEPSEEK_API_KEY",
            model: "",
            reason: "detected DEEPSEEK_API_KEY in environment",
        };
    }
    if ollama_reachable {
        return DetectedProvider {
            default_kind: "openai",
            name: Some("ollama"),
            api_base: OLLAMA_OPENAI_API_BASE,
            api_key_ref: "",
            model: "",
            reason: "detected local Ollama OpenAI-compatible server on port 11434",
        };
    }
    DetectedProvider {
        default_kind: "openai",
        name: None,
        api_base: "https://api.openai.com/v1",
        api_key_ref: "env:OPENAI_API_KEY",
        model: "",
        reason: "no API key or local Ollama detected; generated OpenAI env-ref template",
    }
}

fn probe_local_ollama() -> bool {
    let addr: SocketAddr = ([127, 0, 0, 1], 11434).into();
    TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_ok()
}

/// 自动探测工作区项目技术栈与推荐校验命令（RFC-0005 Track E）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedProjectStack {
    pub stack_name: &'static str,
    pub build_cmd: &'static str,
    pub lint_cmd: &'static str,
    pub verify_cmd: Option<&'static str>,
}

/// 按项目根标志文件（`Cargo.toml` / `package.json` / `pyproject.toml` / `go.mod`）探测推荐验证命令。
#[must_use]
pub fn detect_project_stack(workdir: &Utf8Path) -> DetectedProjectStack {
    if workdir.join("Cargo.toml").exists() {
        return DetectedProjectStack {
            stack_name: "Rust (Cargo)",
            build_cmd: "cargo check --workspace",
            lint_cmd: "cargo clippy --workspace --all-targets -- -D warnings",
            verify_cmd: Some("cargo test --lib"),
        };
    }
    if workdir.join("package.json").exists() {
        return DetectedProjectStack {
            stack_name: "Node.js / TypeScript",
            build_cmd: "npm run build",
            lint_cmd: "npm run lint",
            verify_cmd: Some("npm test"),
        };
    }
    if workdir.join("pyproject.toml").exists() || workdir.join("pytest.ini").exists() {
        return DetectedProjectStack {
            stack_name: "Python",
            build_cmd: "python -m compileall .",
            lint_cmd: "ruff check .",
            verify_cmd: Some("pytest -q"),
        };
    }
    if workdir.join("go.mod").exists() {
        return DetectedProjectStack {
            stack_name: "Go",
            build_cmd: "go build ./...",
            lint_cmd: "go vet ./...",
            verify_cmd: Some("go test ./..."),
        };
    }
    DetectedProjectStack {
        stack_name: "Generic",
        build_cmd: "<your build command>",
        lint_cmd: "<your lint command>",
        verify_cmd: None,
    }
}

/// 渲染精简核心版 `config.toml`（前 3 项核心配置：Provider / Model / Verify；其余高级旋钮折叠为注释）。
#[must_use]
pub fn render_starter_config(detected: &DetectedProvider) -> String {
    render_starter_config_for_stack(detected, None)
}

/// 结合工作区技术栈探测结果渲染 `config.toml`（自动预填 `[verify] command`）。
#[must_use]
pub fn render_starter_config_for_stack(
    detected: &DetectedProvider,
    stack: Option<&DetectedProjectStack>,
) -> String {
    let name_line = detected
        .name
        .map_or_else(String::new, |n| format!("name = \"{n}\"\n"));
    let verify_line = stack.and_then(|s| s.verify_cmd).map_or_else(
        || "# command = \"cargo test\"".to_string(),
        |cmd| format!("command = \"{cmd}\""),
    );
    format!(
        "# minicoding-rs configuration (generated by `minicoding init`)\n\
         # Security: keep credentials in environment variables (`env:VAR`) or `minicoding cred store`.\n\n\
         # ── Core (3 settings most users need) ────────────────────────────────────────\n\
         [provider]\n\
         default = \"{}\"\n\
         {name_line}\
         api_base = \"{}\"\n\
         api_key = \"{}\"\n\
         model = \"{}\"\n\n\
         [verify]\n\
         {verify_line}\n\n\
         [storage]\n\
         backend = \"sqlite\"\n\n\
         # ── Advanced (sensible defaults active; uncomment only when needed) ─────────\n\
         # [context]\n\
         # budget_ratio = 0.85\n\
         # compress = true\n\
         # summarize_max_tokens = 1024\n\
         # max_budget_usd = 5.0\n\
         #\n\
         # [tools]\n\
         # profile = \"full\"                  # minimal | standard | full\n\
         # allow_worktree_setup_hook = false\n\
         #\n\
         # [provider.roles.fast_search]\n\
         # model = \"<fast-model-id>\"\n",
        detected.default_kind, detected.api_base, detected.api_key_ref, detected.model
    )
}

fn render_starter_agents_md(stack: &DetectedProjectStack) -> String {
    let test_cmd = stack.verify_cmd.unwrap_or("<your test command>");
    format!(
        "# AGENTS.md\n\n\
         ## Project Stack\n\
         - Detected stack: {stack_name}\n\n\
         ## Build & Test Commands\n\
         - Build / check: `{build_cmd}`\n\
         - Lint: `{lint_cmd}`\n\
         - Unit tests: `{test_cmd}`\n\n\
         ## Coding Guidelines\n\
         - Prefer `fs.read(with_hashes=true)` with Hashline line-addressed `fs.edit` / `fs.multiedit`.\n\
         - Keep changes minimal, deterministic, and verified by tests before concluding.\n\
         - Never commit secrets, `.env`, or credentials.\n",
        stack_name = stack.stack_name,
        build_cmd = stack.build_cmd,
        lint_cmd = stack.lint_cmd,
    )
}

fn render_starter_permissions_toml(stack: &DetectedProjectStack) -> String {
    let allow_entries = match stack.stack_name {
        "Rust (Cargo)" => {
            "  \"shell.run:cargo test\",\n  \"shell.run:cargo clippy\",\n  \"shell.run:cargo check\",\n"
        }
        "Node.js / TypeScript" => "  \"shell.run:npm test\",\n  \"shell.run:npm run lint\",\n",
        "Python" => "  \"shell.run:pytest\",\n  \"shell.run:ruff check\",\n",
        "Go" => "  \"shell.run:go test\",\n  \"shell.run:go vet\",\n",
        _ => "  # \"shell.run:cargo test\",\n",
    };
    format!(
        "# Project-level declarative permission rules (`.minicoding/permissions.toml`)\n\
         # Evaluated after L0 hard blacklists; `deny` always wins over `allow`.\n\
         # Shell allow prefixes are validated via the pure-Rust Shell AST (compound commands never match).\n\n\
         allow = [\n\
         {allow_entries}\
         ]\n\n\
         deny = [\n\
           \"shell.run:git push --force\",\n\
         ]\n"
    )
}

fn ensure_not_symlink(path: &std::path::Path) -> Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        anyhow::bail!("refusing to write through symlink: {}", path.display());
    }
    Ok(())
}

/// 将配置、推荐 `.minicoding/permissions.toml` 与可选 `AGENTS.md` 写入磁盘（可独立单测）。
///
/// # Errors
/// 目录创建、符号链接拒止或文件写入失败时返回错误。
pub fn write_init_files(
    config_path: &Utf8Path,
    workdir: &Utf8Path,
    detected: &DetectedProvider,
    force: bool,
    write_agents_md: bool,
) -> Result<(bool, bool)> {
    let stack = detect_project_stack(workdir);
    let mut wrote_config = false;
    if force || !config_path.exists() {
        ensure_not_symlink(config_path.as_std_path())?;
        if let Some(parent) = config_path.parent()
            && !parent.as_str().is_empty()
        {
            paths::ensure_private_dir(parent)
                .with_context(|| format!("failed to create private config dir {parent}"))?;
        }
        let body = render_starter_config_for_stack(detected, Some(&stack));
        write_private(config_path.as_std_path(), body.as_bytes())
            .with_context(|| format!("failed to write {config_path}"))?;
        wrote_config = true;
    }

    let perm_dir = workdir.join(".minicoding");
    let perm_path = perm_dir.join("permissions.toml");
    if force || !perm_path.exists() {
        ensure_not_symlink(perm_dir.as_std_path())?;
        ensure_not_symlink(perm_path.as_std_path())?;
        std::fs::create_dir_all(perm_dir.as_std_path())
            .with_context(|| format!("failed to create {perm_dir}"))?;
        let perm_body = render_starter_permissions_toml(&stack);
        std::fs::write(perm_path.as_std_path(), perm_body)
            .with_context(|| format!("failed to write {perm_path}"))?;
    }

    let mut wrote_agents = false;
    if write_agents_md {
        let agents_path = workdir.join("AGENTS.md");
        if !agents_path.exists() {
            ensure_not_symlink(agents_path.as_std_path())?;
            let agents_md = render_starter_agents_md(&stack);
            std::fs::write(agents_path.as_std_path(), agents_md)
                .with_context(|| format!("failed to write {agents_path}"))?;
            wrote_agents = true;
        }
    }
    Ok((wrote_config, wrote_agents))
}

/// 交互式引导收集纯 `OpenAI` 兼容网关、端点、模型与 Keyring API Key（零硬编码过时模型名）。
fn run_interactive_provider_wizard()
-> Result<(DetectedProvider, Option<String>, Option<String>, bool)> {
    println!(
        "minicoding init — 30 秒交互式配置向导（纯 OpenAI 协议；凭证存系统 Keyring / 0600 文件，绝不写入 config.toml）"
    );
    println!("选择 OpenAI 兼容网关预设:");
    println!("  [1] OpenAI / 兼容网关（/v1/chat/completions，默认）");
    println!("  [2] OpenAI Responses API（/v1/responses）");
    println!("  [3] DeepSeek（OpenAI 兼容）");
    println!("  [4] 本机 Ollama / vLLM / LM Studio（http://localhost:11434/v1，免 API Key）");
    let choice = prompt_line("请输入编号 [1-4，回车默认 1]: ")?;
    let mut detected = match choice.trim() {
        "2" => DetectedProvider {
            default_kind: "openai-responses",
            name: None,
            api_base: "https://api.openai.com/v1",
            api_key_ref: "",
            model: "",
            reason: "selected OpenAI Responses API interactively",
        },
        "3" => DetectedProvider {
            default_kind: "openai",
            name: Some("deepseek"),
            api_base: "https://api.deepseek.com/v1",
            api_key_ref: "",
            model: "",
            reason: "selected DeepSeek OpenAI-compatible preset interactively",
        },
        "4" => DetectedProvider {
            default_kind: "openai",
            name: Some("ollama"),
            api_base: OLLAMA_OPENAI_API_BASE,
            api_key_ref: "",
            model: "",
            reason: "selected local Ollama OpenAI-compatible preset interactively",
        },
        _ => DetectedProvider {
            default_kind: "openai",
            name: None,
            api_base: "https://api.openai.com/v1",
            api_key_ref: "",
            model: "",
            reason: "selected OpenAI interactively",
        },
    };

    let base_in = prompt_line(&format!("API Base [回车默认 {}]: ", detected.api_base))?;
    let custom_api_base = (!base_in.trim().is_empty()).then(|| base_in.trim().to_string());
    let effective_base = custom_api_base.as_deref().unwrap_or(detected.api_base);
    let mut stored_in_keyring = false;
    let mut probe_key = String::new();

    if is_loopback_api_base(effective_base) {
        println!(
            "提示：本机 Ollama 兼容 OpenAI 协议时建议设置环境变量 OLLAMA_CONTEXT_LENGTH=32768 以避免默认 4K 截断。"
        );
    } else {
        let secret = rpassword::prompt_password(
            "请输入 API Key（隐藏回显，将安全存入系统 Keyring；留空则稍后配置环境变量）: ",
        )
        .unwrap_or_default();
        let trimmed_secret = secret.trim();
        if trimmed_secret.is_empty() {
            let env_name = if detected.name == Some("deepseek") {
                "DEEPSEEK_API_KEY"
            } else {
                "OPENAI_API_KEY"
            };
            detected.api_key_ref = if detected.name == Some("deepseek") {
                "env:DEEPSEEK_API_KEY"
            } else {
                "env:OPENAI_API_KEY"
            };
            if let Ok(env_val) = std::env::var(env_name)
                && !env_val.trim().is_empty()
            {
                probe_key = env_val.trim().to_string();
            }
        } else {
            crate::cli::cred::store_api_key(trimmed_secret)
                .context("保存 API Key 至系统凭证存储失败")?;
            stored_in_keyring = true;
            probe_key = trimmed_secret.to_string();
            println!("已将 API Key 安全写入系统 Keyring / 0600 凭证存储（C-04）。");
        }
    }

    // 短超时（2s）自动探测当前 OpenAI 兼容网关可用模型列表，消除首次配置手敲模型 ID 拼错成本。
    let custom_model = prompt_model_with_probe(effective_base, &probe_key)?;
    Ok((detected, custom_api_base, custom_model, stored_in_keyring))
}

/// 探测 `GET <api_base>/models` 并交互式引导选择默认模型 ID（探测为空时回退直接输入）。
fn prompt_model_with_probe(effective_base: &str, probe_key: &str) -> Result<Option<String>> {
    let probed_models = probe_models_best_effort(effective_base, probe_key);
    if probed_models.is_empty() {
        let model_in = prompt_line("默认模型 ID（留空则通过 OPENAI_MODEL 或 config.toml 指定）: ")?;
        return Ok((!model_in.trim().is_empty()).then(|| model_in.trim().to_string()));
    }
    let shown: Vec<&str> = probed_models.iter().take(15).map(String::as_str).collect();
    println!(
        "已从 {effective_base}/models 探测到 {} 个可用模型（展示前 {} 个）：",
        probed_models.len(),
        shown.len()
    );
    for (idx, id) in shown.iter().enumerate() {
        println!("  [{:>2}] {id}", idx + 1);
    }
    let model_in = prompt_line(&format!(
        "输入编号 [1-{}] 或直接输入模型 ID（回车跳过）: ",
        shown.len()
    ))?;
    Ok(resolve_probed_model_choice(&model_in, &shown))
}

/// 2 秒短超时 best-effort 探测 `GET <api_base>/models`（失败静默返回空列表，不阻断 `minicoding init`）。
fn probe_models_best_effort(api_base: &str, api_key: &str) -> Vec<String> {
    if !is_loopback_api_base(api_base) && api_key.trim().is_empty() {
        return Vec::new();
    }
    let key = if is_loopback_api_base(api_base) {
        ""
    } else {
        api_key
    };
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return Vec::new();
    };
    rt.block_on(minicoding_providers::probe_openai_models(
        api_base,
        key,
        Duration::from_secs(2),
    ))
    .unwrap_or_default()
}

/// 解析用户在探测候选列表中的输入：支持 1-based 编号或直接输入自定义模型 ID。
fn resolve_probed_model_choice(input: &str, candidates: &[&str]) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(idx) = trimmed.parse::<usize>()
        && idx >= 1
        && idx <= candidates.len()
    {
        return Some(candidates[idx - 1].to_string());
    }
    Some(trimmed.to_string())
}

/// 执行 `minicoding init` 向导（终端交互模式下引导选择 Provider、确认模型并安全写入 Keyring）。
///
/// # Errors
/// 路径解析、终端交互读取或文件写入失败时返回错误。
pub fn run_init_command(cmd: &InitCommand) -> Result<()> {
    use std::io::IsTerminal;

    let mut detected =
        detect_provider_from_env_with(|k| std::env::var(k).ok(), probe_local_ollama());
    let config_path =
        paths::config_path().context("failed to resolve ~/.minicoding/config.toml")?;
    let workdir = Utf8PathBuf::from(&cmd.workdir);

    let interactive_tty =
        !cmd.yes && std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let needs_onboarding = detected.reason.starts_with("no API key") || cmd.force;
    let mut custom_api_base: Option<String> = None;
    let mut custom_model: Option<String> = None;
    let mut stored_in_keyring = false;

    if interactive_tty && needs_onboarding && (cmd.force || !config_path.exists()) {
        let (d, base, model, stored) = run_interactive_provider_wizard()?;
        detected = d;
        custom_api_base = base;
        custom_model = model;
        stored_in_keyring = stored;
    } else {
        println!("minicoding init — {}", detected.reason);
        println!(
            "  provider = {} | model = {} | storage = sqlite",
            detected.default_kind, detected.model
        );
    }

    if !cmd.yes && config_path.exists() && !cmd.force {
        println!("Existing config preserved at {config_path} (pass `--force` to overwrite).");
    }

    let (wrote_cfg, wrote_agents) = write_init_files_with_overrides(
        &config_path,
        &workdir,
        &detected,
        custom_api_base.as_deref(),
        custom_model.as_deref(),
        cmd.force,
        !cmd.no_agents_md,
    )?;

    if wrote_cfg {
        println!("Created {config_path} (mode 0600, sqlite backend enabled).");
    } else {
        println!("Skipped {config_path} (already exists).");
    }
    if wrote_agents {
        println!("Created {workdir}/AGENTS.md starter guide.");
    }
    if stored_in_keyring
        || is_loopback_api_base(custom_api_base.as_deref().unwrap_or(detected.api_base))
        || !detected.api_key_ref.is_empty()
    {
        println!("Ready! Run `minicoding --session` or `minicoding \"explain this repo\"`.");
    }
    Ok(())
}

fn prompt_line(prompt: &str) -> Result<String> {
    use std::io::Write as _;
    print!("{prompt}");
    std::io::stdout().flush().context("flush stdout")?;
    let mut line = String::new();
    std::io::stdin()
        .read_line(&mut line)
        .context("read interactive input")?;
    Ok(line)
}

/// 清理控制字符（含 `\r`/`\n`）并转义 `\` 与 `"`，保证写入 `config.toml` 的单行基本字符串合法且防注入。
fn escape_toml_basic_string(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        if c.is_control() {
            continue;
        }
        if matches!(c, '\\' | '"') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn write_init_files_with_overrides(
    config_path: &Utf8Path,
    workdir: &Utf8Path,
    detected: &DetectedProvider,
    api_base_override: Option<&str>,
    model_override: Option<&str>,
    force: bool,
    write_agents_md: bool,
) -> Result<(bool, bool)> {
    let (wrote_cfg, wrote_agents) =
        write_init_files(config_path, workdir, detected, force, write_agents_md)?;
    if wrote_cfg && (api_base_override.is_some() || model_override.is_some()) {
        ensure_not_symlink(config_path.as_std_path())?;
        let mut text = minicoding_core::util::read_file_strict_bounded_utf8(
            config_path.as_std_path(),
            256 * 1024,
        )
        .with_context(|| format!("failed to re-read {config_path}"))?;
        if let Some(base) = api_base_override {
            let esc = escape_toml_basic_string(base.trim());
            text = text.replacen(
                &format!("api_base = \"{}\"", detected.api_base),
                &format!("api_base = \"{esc}\""),
                1,
            );
        }
        if let Some(model) = model_override {
            let esc = escape_toml_basic_string(model.trim());
            text = text.replacen(
                &format!("model = \"{}\"", detected.model),
                &format!("model = \"{esc}\""),
                1,
            );
        }
        write_private(config_path.as_std_path(), text.as_bytes())
            .with_context(|| format!("failed to update {config_path}"))?;
    }
    Ok((wrote_cfg, wrote_agents))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;

    #[test]
    fn detects_provider_priority_and_renders_valid_runtime_config() {
        let openai = detect_provider_from_env_with(
            |k| (k == "OPENAI_API_KEY").then(|| "sk-openai".into()),
            true,
        );
        assert_eq!(openai.default_kind, "openai");
        assert_eq!(openai.api_key_ref, "env:OPENAI_API_KEY");
        assert!(openai.model.is_empty(), "must not hardcode outdated model");

        let ollama = detect_provider_from_env_with(|_| None, true);
        assert_eq!(ollama.default_kind, "openai");
        assert_eq!(ollama.name, Some("ollama"));
        assert_eq!(ollama.api_base, OLLAMA_OPENAI_API_BASE);
        assert!(ollama.model.is_empty());

        let rendered = render_starter_config(&openai);
        let parsed: minicoding_core::config::RuntimeConfig =
            toml::from_str(&rendered).expect("rendered starter config must parse as RuntimeConfig");
        assert_eq!(parsed.provider.default, "openai");
        assert_eq!(
            parsed.storage.backend,
            minicoding_core::config::StorageBackend::Sqlite
        );
        assert_eq!(parsed.context.summarize_max_tokens, 1024);
    }

    #[test]
    fn write_init_files_creates_config_and_agents_without_clobbering() {
        let tmp = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
        let cfg_path = root.join("home").join("config.toml");
        let workdir = root.join("repo");
        std::fs::create_dir_all(workdir.as_std_path()).unwrap();
        std::fs::write(
            workdir.join("Cargo.toml").as_std_path(),
            "[package]\nname = \"demo\"\n",
        )
        .unwrap();

        let detected = detect_provider_from_env_with(|_| None, false);
        let (w_cfg, w_agents) =
            write_init_files(&cfg_path, &workdir, &detected, false, true).expect("init write");
        assert!(w_cfg);
        assert!(w_agents);
        let cfg_text = std::fs::read_to_string(cfg_path.as_std_path()).unwrap();
        assert!(cfg_text.contains("command = \"cargo test --lib\""));
        let agents_text = std::fs::read_to_string(workdir.join("AGENTS.md").as_std_path()).unwrap();
        assert!(agents_text.contains("Rust (Cargo)"));
        let loaded_perms = minicoding_core::policy::ProjectPermissions::load_from_workdir(&workdir)
            .expect("starter .minicoding/permissions.toml must parse");
        assert!(
            loaded_perms
                .allow
                .iter()
                .any(|r| r == "shell.run:cargo test")
        );

        // Second call without --force must preserve existing files
        let (w_cfg2, w_agents2) =
            write_init_files(&cfg_path, &workdir, &detected, false, true).expect("second write");
        assert!(!w_cfg2);
        assert!(!w_agents2);
    }

    #[test]
    fn write_init_files_with_overrides_strips_control_chars_and_keeps_valid_toml() {
        let tmp = tempfile::tempdir().unwrap();
        let root = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
        let cfg_path = root.join("home").join("config.toml");
        let workdir = root.join("repo");
        std::fs::create_dir_all(workdir.as_std_path()).unwrap();

        let detected = detect_provider_from_env_with(|_| None, false);
        let (wrote, _) = write_init_files_with_overrides(
            &cfg_path,
            &workdir,
            &detected,
            Some("https://example.com/v1\r\n[evil]"),
            Some("custom-\"model\"\\v1\n"),
            true,
            false,
        )
        .expect("override write");
        assert!(wrote);

        let cfg_text = std::fs::read_to_string(cfg_path.as_std_path()).unwrap();
        let parsed: minicoding_core::config::RuntimeConfig =
            toml::from_str(&cfg_text).expect("sanitized config must remain valid TOML");
        assert_eq!(parsed.provider.api_base, "https://example.com/v1[evil]");
        assert_eq!(parsed.provider.model, "custom-\"model\"\\v1");
    }

    #[test]
    fn resolve_probed_model_choice_handles_index_custom_and_empty() {
        let list = ["gpt-4o", "deepseek-chat", "qwen2.5-coder:32b"];
        assert_eq!(
            resolve_probed_model_choice("2\n", &list).as_deref(),
            Some("deepseek-chat")
        );
        assert_eq!(
            resolve_probed_model_choice("  custom-model  ", &list).as_deref(),
            Some("custom-model")
        );
        assert_eq!(
            resolve_probed_model_choice("99", &list).as_deref(),
            Some("99")
        );
        assert_eq!(resolve_probed_model_choice("   \n", &list), None);
    }
}
