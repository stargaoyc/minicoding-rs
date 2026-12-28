//! `minicoding models list|sync|probe` 子命令：查看本地/内置模型目录、从 Models.dev 同步，
//! 或直接探测当前 `OpenAI` 兼容网关（云端 / 本地 Ollama / vLLM）实时可用模型 ID。

use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use minicoding_core::provider::ModelSpec;
use minicoding_providers::{
    DEFAULT_MODELS_CATALOG_URL, fetch_remote_catalog, is_loopback_api_base,
    merge_and_save_local_models, probe_openai_models,
};
use std::collections::BTreeMap;
use std::time::Duration;

/// 常见内置代表模型（供 `models list` 展示内置默认参考）。
const BUILTIN_SAMPLE_MODELS: &[&str] = &[
    "claude-opus-4",
    "claude-sonnet-4",
    "claude-haiku-4",
    "gpt-5",
    "gpt-4o",
    "gpt-4o-mini",
    "o3",
    "deepseek-chat",
    "deepseek-reasoner",
    "gemini-2.5-pro",
    "gemini-2.5-flash",
    "qwen-max",
    "qwen-32b",
];

/// `minicoding models` 子命令。
#[derive(Args, Debug)]
pub struct ModelsCommand {
    #[command(subcommand)]
    action: ModelsAction,
}

#[derive(Subcommand, Debug)]
enum ModelsAction {
    /// 列出内置与本地 `~/.minicoding/models.json` 中已配置的模型规格。
    List {
        /// 按模型名子串过滤（大小写不敏感）。
        #[arg(long)]
        filter: Option<String>,
    },
    /// 从 Models.dev（或自定义 JSON URL）同步模型窗口、视觉支持与价格至 `~/.minicoding/models.json`。
    Sync {
        /// 数据源 URL（默认 `https://models.dev/api.json`）。
        #[arg(long, default_value = DEFAULT_MODELS_CATALOG_URL)]
        url: String,
        /// 可选按 provider 过滤（如 `openai`、`anthropic`、`deepseek`、`google`）。
        #[arg(long)]
        provider: Option<String>,
        /// 仅拉取解析并打印统计，不写入磁盘。
        #[arg(long)]
        dry_run: bool,
        /// 覆盖而非合并本地已有条目（默认合并，保留用户自定义模型）。
        #[arg(long)]
        replace: bool,
    },
    /// 实时探测当前 `OpenAI` 兼容网关的 `GET <api_base>/models` 端点，列出可用模型 ID（免手敲猜测）。
    Probe {
        /// API base URL 覆盖（缺省继承 `OPENAI_API_BASE` 或 `config.toml`）。
        #[arg(long, env = "OPENAI_API_BASE")]
        api_base: Option<String>,
        /// API key 覆盖（本机环回端点自动忽略云端环境变量密钥，防泄密 C-04）。
        #[arg(long, env = "OPENAI_API_KEY")]
        api_key: Option<String>,
        /// 按模型 ID 子串过滤（大小写不敏感）。
        #[arg(long)]
        filter: Option<String>,
        /// 探测超时秒数（默认 5 秒）。
        #[arg(long, default_value_t = 5)]
        timeout_sec: u64,
    },
}

/// 执行 `minicoding models` 子命令。
///
/// # Errors
/// 网络拉取、解析或落盘失败时返回错误。
pub fn run_models_command(cmd: &ModelsCommand) -> Result<()> {
    match &cmd.action {
        ModelsAction::List { filter } => run_list(filter.as_deref()),
        ModelsAction::Sync {
            url,
            provider,
            dry_run,
            replace,
        } => {
            let rt = tokio::runtime::Runtime::new().context("启动 tokio 运行时失败")?;
            rt.block_on(run_sync(url, provider.as_deref(), *dry_run, *replace))
        }
        ModelsAction::Probe {
            api_base,
            api_key,
            filter,
            timeout_sec,
        } => {
            let rt = tokio::runtime::Runtime::new().context("启动 tokio 运行时失败")?;
            rt.block_on(run_probe(
                api_base.as_deref(),
                api_key.as_deref(),
                filter.as_deref(),
                Duration::from_secs((*timeout_sec).clamp(1, 30)),
            ))
        }
    }
}

fn models_json_path() -> Result<camino::Utf8PathBuf> {
    let home = minicoding_core::paths::minicoding_home().context("无法解析 MINICODING_HOME")?;
    Ok(home.join("models.json"))
}

fn load_existing_models(path: &camino::Utf8Path) -> BTreeMap<String, ModelSpec> {
    const MAX_MODELS_JSON_BYTES: usize = 8 * 1024 * 1024;
    let std_path = path.as_std_path();
    let Ok(meta) = std::fs::symlink_metadata(std_path) else {
        return BTreeMap::new();
    };
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_MODELS_JSON_BYTES as u64
    {
        return BTreeMap::new();
    }
    let Ok(raw) = minicoding_core::util::read_file_bounded_utf8(std_path, MAX_MODELS_JSON_BYTES)
    else {
        return BTreeMap::new();
    };
    serde_json::from_str::<BTreeMap<String, ModelSpec>>(&raw).unwrap_or_default()
}

fn run_list(filter: Option<&str>) -> Result<()> {
    let path = models_json_path()?;
    let local = load_existing_models(&path);
    let mut rows: BTreeMap<String, (ModelSpec, &'static str)> = BTreeMap::new();

    for &name in BUILTIN_SAMPLE_MODELS {
        if let Some(spec) = minicoding_core::provider::lookup_model(name) {
            rows.insert(name.to_string(), (spec, "builtin"));
        }
    }
    for (name, spec) in local {
        rows.insert(name, (spec, "local"));
    }

    let filter_l = filter.map(str::to_ascii_lowercase);
    println!(
        "{:<34} {:>10} {:>9} {:>6} {:>11} {:>11}  SOURCE",
        "MODEL", "CONTEXT", "MAX_OUT", "VISION", "IN $/1M", "OUT $/1M"
    );
    let mut shown = 0usize;
    for (name, (spec, src)) in rows {
        if let Some(ref f) = filter_l
            && !name.to_ascii_lowercase().contains(f)
        {
            continue;
        }
        println!(
            "{:<34} {:>10} {:>9} {:>6} {:>11.3} {:>11.3}  {}",
            name,
            spec.context_window,
            spec.max_output,
            if spec.supports_vision { "yes" } else { "no" },
            spec.input_per_million,
            spec.output_per_million,
            src,
        );
        shown += 1;
    }
    println!(
        "\n共 {shown} 个模型（本地覆盖文件：{path}；运行 `minicoding models sync` 可同步最新目录）"
    );
    Ok(())
}

async fn run_sync(
    url: &str,
    provider_filter: Option<&str>,
    dry_run: bool,
    replace: bool,
) -> Result<()> {
    println!("正在从 {url} 拉取模型目录…");
    let fetched = fetch_remote_catalog(url, provider_filter)
        .await
        .with_context(|| format!("同步模型目录失败: {url}"))?;
    if fetched.is_empty() {
        anyhow::bail!("远端目录未解析到任何有效模型条目");
    }

    if dry_run {
        let path = models_json_path()?;
        println!(
            "[dry-run] 拉取 {} 个模型（目标文件：{path}）",
            fetched.len()
        );
        return Ok(());
    }

    let report =
        merge_and_save_local_models(&fetched, !replace).context("写入本地 models.json 失败")?;

    println!(
        "已同步 {} 个模型（新增/更新 {} 条，本地共 {} 条）至 {}",
        fetched.len(),
        report.added_or_updated,
        report.total_models,
        report.target_path
    );
    Ok(())
}

async fn run_probe(
    api_base_override: Option<&str>,
    api_key_override: Option<&str>,
    filter: Option<&str>,
    timeout: Duration,
) -> Result<()> {
    let cfg = minicoding_core::config::load_config().unwrap_or_default();
    let file_base = if cfg.provider.api_base.trim().is_empty() {
        "https://api.openai.com/v1"
    } else {
        cfg.provider.api_base.trim()
    };
    let effective_base = api_base_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(file_base);

    // C-04：探测本机环回端点时绝不外发云端配置或宿主 OPENAI_API_KEY。
    let target_is_loopback = is_loopback_api_base(effective_base);
    let env_key = std::env::var("OPENAI_API_KEY").ok();
    let env_base_is_loopback =
        std::env::var("OPENAI_API_BASE").is_ok_and(|b| is_loopback_api_base(&b));
    let effective_key = match api_key_override {
        Some(k) if target_is_loopback && !env_base_is_loopback && env_key.as_deref() == Some(k) => {
            String::new()
        }
        Some(k) => k.to_string(),
        None if target_is_loopback => String::new(),
        None if !cfg.provider.api_key.is_empty() => cfg.provider.api_key.clone(),
        None => crate::cli::cred::load_api_key()
            .ok()
            .flatten()
            .unwrap_or_default(),
    };

    let models = probe_openai_models(effective_base, &effective_key, timeout)
        .await
        .with_context(|| format!("探测模型列表失败: {effective_base}/models"))?;
    let filter_l = filter.map(str::to_ascii_lowercase);
    let mut shown = 0usize;
    for id in &models {
        if let Some(ref f) = filter_l
            && !id.to_ascii_lowercase().contains(f)
        {
            continue;
        }
        println!("{id}");
        shown += 1;
    }
    eprintln!("共发现 {shown} 个可用模型（端点：{effective_base}）");
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;

    #[test]
    fn load_existing_models_missing_file_returns_empty() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let missing = camino::Utf8PathBuf::from_path_buf(tmp.path().join("missing.json")).unwrap();
        assert!(load_existing_models(&missing).is_empty());
    }
}
