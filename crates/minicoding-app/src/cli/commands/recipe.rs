//! 参数化声明式工作流（`minicoding recipe list|run`，全面收口至参数化 `SKILL.md`，RFC-0006 Track 7）。
//!
//! - 统一由 `DiskSkillStore` 扫描 `<workdir>/.minicoding/skills/<name>/SKILL.md`（项目级优先）
//!   与 `~/.minicoding/skills/<name>/SKILL.md`（用户级），不再维护独立的 `.minicoding/recipes/*.toml`；
//! - `SKILL.md` frontmatter 支持 `params`（如 `crate*, severity=all`）、`sandbox` 与 `verify_command`；
//! - `recipe run <name> --param k=v` 复用 `minicoding_core::skill::render_template` 校验必填参数与渲染模板，
//!   随后经 `exec` 非交互 fail-closed 沙箱链路与 Verification Gate 执行。

use anyhow::{Context, Result, bail};
use camino::{Utf8Path, Utf8PathBuf};
use clap::{Args, Subcommand};
use minicoding_core::skill::{SkillParam, SkillStore, render_template};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

use crate::cli::commands::exec::{ExecCommand, OutputFormat, SandboxArg, run_exec_command};

/// 配方参数声明（与 `minicoding_core::skill::SkillParam` 统一）。
pub type RecipeParam = SkillParam;

/// 参数化工作流规格（映射自参数化 `SKILL.md`）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecipeSpec {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// 默认沙箱策略（`read-only` | `workspace-write` | `external-sandbox`；默认 `read-only`）。
    #[serde(default = "default_recipe_sandbox")]
    pub sandbox: String,
    /// 可选完成前校验命令（记录在提示上下文中供 Verification Gate 使用）。
    #[serde(default)]
    pub verify_command: Option<String>,
    #[serde(default)]
    pub params: Vec<RecipeParam>,
    /// 支持 `{{param_name}}` 占位的任务提示模板。
    pub prompt_template: String,
}

fn default_recipe_sandbox() -> String {
    "read-only".to_string()
}

/// `recipe` 子命令。
#[derive(Args, Debug)]
pub struct RecipeCommand {
    #[command(subcommand)]
    pub action: RecipeAction,
}

/// `recipe` 操作类型。
#[derive(Subcommand, Debug)]
pub enum RecipeAction {
    /// 列出当前工作区与用户目录下所有可用参数化 `SKILL.md` 工作流。
    List {
        /// 工作目录（默认当前目录）。
        #[arg(long, default_value = ".")]
        workdir: String,
    },
    /// 按名称渲染并执行指定参数化 `SKILL.md` 工作流（非交互，复用 fail-closed `exec` 沙箱链路）。
    Run {
        /// 技能 / 工作流名称。
        name: String,
        /// 模板参数（可重复，格式 `key=value`）。
        #[arg(long = "param", value_name = "KEY=VALUE")]
        params: Vec<String>,
        /// 工作目录（默认当前目录）。
        #[arg(long, default_value = ".")]
        workdir: String,
        /// 输出格式（`text` | `json`）。
        #[arg(long, value_enum, default_value_t = OutputFormat::Text)]
        output: OutputFormat,
        /// 自动批准 Ask 级权限请求（缺省 fail-closed 拒绝）。
        #[arg(long)]
        auto_approve: bool,
    },
}

/// 从 `DiskSkillStore` 加载全部参数化 `SKILL.md` 工作流（项目级覆盖用户级，按名称字典序确定性返回）。
#[must_use]
pub fn load_recipes(workdir: &Utf8Path) -> Vec<RecipeSpec> {
    let mut by_name: BTreeMap<String, RecipeSpec> = BTreeMap::new();
    if let Ok(skill_store) = minicoding_store::skills::DiskSkillStore::new(&workdir.to_owned()) {
        for info in skill_store.list_skills() {
            if let Ok(Some(skill)) = skill_store.get_skill(&info.name) {
                by_name.insert(
                    skill.name.clone(),
                    RecipeSpec {
                        name: skill.name,
                        description: skill.description,
                        sandbox: skill.sandbox.unwrap_or_else(default_recipe_sandbox),
                        verify_command: skill.verify_command,
                        params: skill.params,
                        prompt_template: skill.instructions,
                    },
                );
            }
        }
    }
    by_name.into_values().collect()
}

/// 校验必填参数并渲染工作流提示词模板（复用 `minicoding_core::skill::render_template` 单一引擎）。
///
/// # Errors
/// 当必填参数缺失时返回错误。
#[allow(clippy::implicit_hasher)]
pub fn render_recipe_prompt(
    spec: &RecipeSpec,
    provided: &HashMap<String, String>,
) -> Result<String> {
    let mut rendered = render_template(&spec.prompt_template, &spec.params, provided, &spec.name)
        .map_err(|e| anyhow::anyhow!("recipe {e}"))?;
    if let Some(ref verify_cmd) = spec.verify_command
        && !verify_cmd.trim().is_empty()
    {
        let _ = write!(
            rendered,
            "\n\n[Recipe verification expectation: ensure `{verify_cmd}` succeeds before concluding.]"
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

fn parse_recipe_sandbox(raw: &str) -> Result<SandboxArg> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "read-only" | "readonly" => Ok(SandboxArg::ReadOnly),
        "workspace-write" => Ok(SandboxArg::WorkspaceWrite),
        "external-sandbox" => Ok(SandboxArg::ExternalSandbox),
        other => bail!(
            "unsupported recipe sandbox `{other}` (danger-full-access is forbidden in declarative recipes)"
        ),
    }
}

/// 执行 `minicoding recipe` 子命令。
///
/// # Errors
/// 配方不存在、参数缺失/格式错误或底层 `exec` 失败时返回错误。
pub fn run_recipe_command(cmd: &RecipeCommand) -> Result<i32> {
    match &cmd.action {
        RecipeAction::List { workdir } => {
            let wd = Utf8PathBuf::from(workdir);
            let recipes = load_recipes(&wd);
            if recipes.is_empty() {
                println!(
                    "No parameterized skills found. Place SKILL.md under .minicoding/skills/<name>/ or ~/.minicoding/skills/<name>/."
                );
            } else {
                for r in recipes {
                    println!("{:<24} [sandbox={}] {}", r.name, r.sandbox, r.description);
                }
            }
            Ok(0)
        }
        RecipeAction::Run {
            name,
            params,
            workdir,
            output,
            auto_approve,
        } => {
            let wd = Utf8PathBuf::from(workdir);
            let recipes = load_recipes(&wd);
            let Some(spec) = recipes.into_iter().find(|r| r.name == *name) else {
                bail!("recipe `{name}` not found (run `minicoding recipe list` to inspect)");
            };
            let kv = parse_kv_params(params)?;
            let prompt = render_recipe_prompt(&spec, &kv)?;
            let sandbox = parse_recipe_sandbox(&spec.sandbox)?;
            let exec_cmd = ExecCommand {
                sandbox,
                output: *output,
                auto_approve: *auto_approve,
                i_understand_full_access: false,
                prompt,
                workdir: workdir.clone(),
                provider: None,
                provider_name: None,
                model: None,
                api_base: None,
                api_key: None,
                verify: spec.verify_command.clone(),
                max_budget_usd: None,
                review: false,
                ephemeral: false,
            };
            run_exec_command(&exec_cmd).with_context(|| format!("failed to run recipe `{name}`"))
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;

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
        let loaded = load_recipes(&wd);
        let spec = loaded
            .into_iter()
            .find(|r| r.name == "fix-lint")
            .expect("skill loaded as recipe");
        assert_eq!(spec.sandbox, "workspace-write");

        let missing = render_recipe_prompt(&spec, &HashMap::new());
        assert!(missing.is_err(), "missing required param must fail");

        let mut provided = HashMap::new();
        provided.insert("crate".to_string(), "minicoding-core".to_string());
        let prompt = render_recipe_prompt(&spec, &provided).expect("render ok");
        assert!(prompt.contains("Inspect crate minicoding-core and resolve all warnings."));
        assert!(prompt.contains("cargo clippy --workspace -- -D warnings"));
        assert!(parse_recipe_sandbox("danger-full-access").is_err());
    }
}
