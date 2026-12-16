//! 30 秒开箱引导向导（`minicoding init [--yes]`，RFC-0004 Track 4）。
//!
//! 解决新用户首次上手配置摩擦力过高的问题：
//! 1. 自动探测环境变量中的 API Key（`ANTHROPIC_API_KEY` / `OPENAI_API_KEY` / `DEEPSEEK_API_KEY`）
//!    或本机 Ollama 服务；
//! 2. 以 `0600` 权限生成 `~/.minicoding/config.toml`（严守 C-04：只写 `env:VAR` 引用，绝不落明文密钥；
//!    默认开启 `[storage] backend = "sqlite"` 与正交 V2 压缩参数）；
//! 3. 可选在当前工作区生成 `AGENTS.md` 项目约束骨架（已有文件绝不覆盖，除非显式 `--force`）。

use anyhow::{Context, Result};
use camino::{Utf8Path, Utf8PathBuf};
use clap::Args;
use minicoding_core::paths;
use minicoding_core::util::fs_private::write_private;
use minicoding_providers::OLLAMA_DEFAULT_API_BASE;
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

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

/// 按优先级自动探测当前宿主机可用的 LLM Provider（纯探测，不外泄凭证）。
#[must_use]
pub fn detect_provider_from_env_with<F>(env_lookup: F, ollama_reachable: bool) -> DetectedProvider
where
    F: Fn(&str) -> Option<String>,
{
    if env_lookup("ANTHROPIC_API_KEY").is_some_and(|v| !v.trim().is_empty()) {
        return DetectedProvider {
            default_kind: "anthropic",
            name: None,
            api_base: "https://api.anthropic.com",
            api_key_ref: "env:ANTHROPIC_API_KEY",
            model: "claude-sonnet-4-20250514",
            reason: "detected ANTHROPIC_API_KEY in environment",
        };
    }
    if env_lookup("OPENAI_API_KEY").is_some_and(|v| !v.trim().is_empty()) {
        return DetectedProvider {
            default_kind: "openai",
            name: None,
            api_base: "https://api.openai.com/v1",
            api_key_ref: "env:OPENAI_API_KEY",
            model: "gpt-4o",
            reason: "detected OPENAI_API_KEY in environment",
        };
    }
    if env_lookup("DEEPSEEK_API_KEY").is_some_and(|v| !v.trim().is_empty()) {
        return DetectedProvider {
            default_kind: "openai",
            name: Some("deepseek"),
            api_base: "https://api.deepseek.com/v1",
            api_key_ref: "env:DEEPSEEK_API_KEY",
            model: "deepseek-chat",
            reason: "detected DEEPSEEK_API_KEY in environment",
        };
    }
    if ollama_reachable {
        return DetectedProvider {
            default_kind: "ollama",
            name: None,
            api_base: OLLAMA_DEFAULT_API_BASE,
            api_key_ref: "",
            model: "qwen2.5-coder:14b",
            reason: "detected local Ollama server on port 11434",
        };
    }
    DetectedProvider {
        default_kind: "openai",
        name: None,
        api_base: "https://api.openai.com/v1",
        api_key_ref: "env:OPENAI_API_KEY",
        model: "gpt-4o",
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
         # model = \"gpt-4o-mini\"\n",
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

/// 将配置、推荐 `.minicoding/permissions.toml` 与可选 `AGENTS.md` 写入磁盘（可独立单测）。
///
/// # Errors
/// 目录创建或文件写入失败时返回错误。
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
            let agents_md = render_starter_agents_md(&stack);
            std::fs::write(agents_path.as_std_path(), agents_md)
                .with_context(|| format!("failed to write {agents_path}"))?;
            wrote_agents = true;
        }
    }
    Ok((wrote_config, wrote_agents))
}

/// 执行 `minicoding init` 向导。
///
/// # Errors
/// 路径解析或文件写入失败时返回错误。
pub fn run_init_command(cmd: &InitCommand) -> Result<()> {
    let detected = detect_provider_from_env_with(|k| std::env::var(k).ok(), probe_local_ollama());
    let config_path =
        paths::config_path().context("failed to resolve ~/.minicoding/config.toml")?;
    let workdir = Utf8PathBuf::from(&cmd.workdir);

    println!("minicoding init — {}", detected.reason);
    println!(
        "  provider = {} | model = {} | storage = sqlite",
        detected.default_kind, detected.model
    );

    if !cmd.yes && config_path.exists() && !cmd.force {
        println!("Existing config preserved at {config_path} (pass `--force` to overwrite).");
    }

    let (wrote_cfg, wrote_agents) = write_init_files(
        &config_path,
        &workdir,
        &detected,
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
    println!("Ready! Run `minicoding --session` or `minicoding \"explain this repo\"`.");
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;

    #[test]
    fn detects_provider_priority_and_renders_valid_runtime_config() {
        let anthropic = detect_provider_from_env_with(
            |k| (k == "ANTHROPIC_API_KEY").then(|| "sk-ant".into()),
            true,
        );
        assert_eq!(anthropic.default_kind, "anthropic");
        assert_eq!(anthropic.api_key_ref, "env:ANTHROPIC_API_KEY");

        let ollama = detect_provider_from_env_with(|_| None, true);
        assert_eq!(ollama.default_kind, "ollama");

        let rendered = render_starter_config(&anthropic);
        let parsed: minicoding_core::config::RuntimeConfig =
            toml::from_str(&rendered).expect("rendered starter config must parse as RuntimeConfig");
        assert_eq!(parsed.provider.default, "anthropic");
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
}
