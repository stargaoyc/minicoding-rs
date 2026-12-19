//! 参数化声明式工作流配方（`minicoding recipe list|run`，TOML Recipes，RFC-0003 Stage 6）。
//!
//! 借鉴 Goose Recipes，但采用已有纯 Rust `toml` 依赖（零已归档 YAML 依赖）：
//! - 扫描 `<workdir>/.minicoding/recipes/*.toml`（项目级优先）与 `~/.minicoding/recipes/*.toml`（用户级）；
//! - 配方声明 `name`、`description`、`sandbox`、`verify_command`、`params` 与 `prompt_template`；
//! - `recipe run <name> --param k=v` 严格校验必填参数、渲染模板后复用 `exec` 子命令的非交互
//!   fail-closed 沙箱执行链路与 Verification Gate。

use anyhow::{Context, Result, bail};
use camino::{Utf8Path, Utf8PathBuf};
use clap::{Args, Subcommand};
use minicoding_core::paths;
use minicoding_core::skill::{SkillParam, SkillStore, render_template};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

use crate::cli::commands::exec::{ExecCommand, OutputFormat, SandboxArg, run_exec_command};

/// 单个配方参数声明。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecipeParam {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub default: Option<String>,
}

/// 声明式 TOML 工作流配方规格。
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
    /// 列出当前工作区与用户目录下所有可用 TOML 配方。
    List {
        /// 工作目录（默认当前目录）。
        #[arg(long, default_value = ".")]
        workdir: String,
    },
    /// 按名称渲染并执行指定 TOML 配方（非交互，复用 fail-closed `exec` 沙箱链路）。
    Run {
        /// 配方名称。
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

/// 加载项目级与用户级全部工作流（同时发现参数化 `SKILL.md` 与兼容 `.minicoding/recipes/*.toml`）。
///
/// 同名优先级：项目级 `recipes/*.toml` > 用户级 `recipes/*.toml` > `SKILL.md`。
#[must_use]
pub fn load_recipes(workdir: &Utf8Path) -> Vec<RecipeSpec> {
    let mut by_name: BTreeMap<String, RecipeSpec> = BTreeMap::new();
    // 1. 统一从 DiskSkillStore 吸收具备参数/沙箱或可执行模板的 SKILL.md 工作流
    if let Ok(skill_store) = minicoding_store::skills::DiskSkillStore::new(&workdir.to_owned()) {
        for info in skill_store.list_skills() {
            if info.params.is_empty() && info.sandbox.is_none() && info.verify_command.is_none() {
                continue;
            }
            if let Ok(Some(skill)) = skill_store.get_skill(&info.name) {
                by_name.insert(
                    skill.name.clone(),
                    RecipeSpec {
                        name: skill.name,
                        description: skill.description,
                        sandbox: skill.sandbox.unwrap_or_else(default_recipe_sandbox),
                        verify_command: skill.verify_command,
                        params: skill
                            .params
                            .into_iter()
                            .map(|p| RecipeParam {
                                name: p.name,
                                description: p.description,
                                required: p.required,
                                default: p.default,
                            })
                            .collect(),
                        prompt_template: skill.instructions,
                    },
                );
            }
        }
    }
    // 2. 兼容加载 legacy TOML recipes（同名时优先覆盖）
    if let Ok(home) = paths::minicoding_home() {
        load_recipes_from_dir(&home.join("recipes"), &mut by_name);
    }
    load_recipes_from_dir(&workdir.join(".minicoding").join("recipes"), &mut by_name);
    by_name.into_values().collect()
}

/// 单个配方文件最大读取字节数（64 KiB，防恶意超大配方文件 `DoS`）。
const MAX_RECIPE_FILE_BYTES: u64 = 64 * 1024;

fn load_recipes_from_dir(dir: &Utf8Path, out: &mut BTreeMap<String, RecipeSpec>) {
    let Ok(entries) = std::fs::read_dir(dir.as_std_path()) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("toml") {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_RECIPE_FILE_BYTES {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        match toml::from_str::<RecipeSpec>(&raw) {
            Ok(spec) if !spec.name.trim().is_empty() => {
                out.insert(spec.name.clone(), spec);
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "failed to parse recipe toml");
            }
        }
    }
}

/// 校验必填参数并渲染配方提示词模板（复用 `minicoding_core::skill::render_template` 单一引擎）。
///
/// # Errors
/// 当必填参数缺失时返回错误。
#[allow(clippy::implicit_hasher)]
pub fn render_recipe_prompt(
    spec: &RecipeSpec,
    provided: &HashMap<String, String>,
) -> Result<String> {
    let skill_params: Vec<SkillParam> = spec
        .params
        .iter()
        .map(|p| SkillParam {
            name: p.name.clone(),
            description: p.description.clone(),
            required: p.required,
            default: p.default.clone(),
        })
        .collect();
    let mut rendered = render_template(&spec.prompt_template, &skill_params, provided, &spec.name)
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
                    "No recipes found. Place *.toml files under .minicoding/recipes/ or ~/.minicoding/recipes/."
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
    fn parses_and_renders_toml_recipe_with_defaults_and_required_check() {
        let raw = r#"
name = "fix-lint"
description = "Run clippy and fix warnings in target crate"
sandbox = "workspace-write"
verify_command = "cargo clippy --workspace -- -D warnings"
prompt_template = "Inspect crate {{crate}} and resolve {{severity}} warnings."

[[params]]
name = "crate"
required = true

[[params]]
name = "severity"
default = "all"
"#;
        let spec: RecipeSpec = toml::from_str(raw).expect("parse toml");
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
