//! 动态模型能力目录与实时花费核算（RFC-0004 Track 2）。
//!
//! 职责：
//! - 维护主流模型家族（`OpenAI` / Anthropic / `DeepSeek` / Gemini / Qwen）的上下文窗口、
//!   输出上限与每百万 token 定价表（`input` / `output` / `cache_read` / `cache_write`）；
//! - 支持 `~/.minicoding/models.json` 本地 JSON 覆盖表与 `MINICODING_CONTEXT_WINDOW`
//!   环境变量最高优先级覆盖；
//! - 提供 [`SessionCostStats`] 用于会话级实时花费、缓存命中率与 `max_budget_usd` 护栏核算。

use crate::provider::Usage;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{LazyLock, RwLock};
use std::time::UNIX_EPOCH;

/// 单个模型的能力与定价规格（美元 / 1M tokens）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelSpec {
    pub context_window: usize,
    pub max_output: usize,
    #[serde(default)]
    pub supports_vision: bool,
    #[serde(default)]
    pub input_per_million: f64,
    #[serde(default)]
    pub output_per_million: f64,
    #[serde(default)]
    pub cache_read_per_million: f64,
    #[serde(default)]
    pub cache_write_per_million: f64,
}

/// 会话级累计用量与实时成本快照（用于 `/cost`、TUI 状态栏与 `max_budget_usd` 硬护栏）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionCostStats {
    pub llm_calls: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub total_cost_usd: f64,
}

impl SessionCostStats {
    /// 累加单次 LLM 调用的用量与估算美元费用。
    pub fn record_usage(&mut self, model: &str, usage: &Usage) {
        self.llm_calls = self.llm_calls.saturating_add(1);
        self.input_tokens = self
            .input_tokens
            .saturating_add(u64::try_from(usage.input_tokens).unwrap_or(u64::MAX));
        self.output_tokens = self
            .output_tokens
            .saturating_add(u64::try_from(usage.output_tokens).unwrap_or(u64::MAX));
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(u64::try_from(usage.cache_read.unwrap_or(0)).unwrap_or(u64::MAX));
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(u64::try_from(usage.cache_write.unwrap_or(0)).unwrap_or(u64::MAX));
        self.total_cost_usd += estimate_usage_cost_usd(model, usage);
    }

    /// 合并子 Agent 统计数据至父会话（确保子 Agent 开销同步计入 `/cost` 与 `max_budget_usd` 护栏）。
    pub fn merge(&mut self, other: &Self) {
        self.llm_calls = self.llm_calls.saturating_add(other.llm_calls);
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(other.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(other.cache_write_tokens);
        if other.total_cost_usd.is_finite() && other.total_cost_usd > 0.0 {
            self.total_cost_usd += other.total_cost_usd;
        }
    }

    /// 累计 Prompt Cache 命中率百分比（`0.0..=100.0`）。
    #[must_use]
    #[allow(clippy::cast_precision_loss)]
    pub fn cache_hit_ratio_pct(&self) -> f64 {
        let denom = self.input_tokens.max(self.cache_read_tokens);
        if denom == 0 {
            return 0.0;
        }
        ((self.cache_read_tokens as f64) / (denom as f64) * 100.0).clamp(0.0, 100.0)
    }

    /// 美元花费的微美元整数表示（`$1.00 = 1_000_000`），便于 `Eq` 状态快照传递。
    #[must_use]
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub fn cost_usd_micros(&self) -> u64 {
        if !self.total_cost_usd.is_finite() || self.total_cost_usd <= 0.0 {
            return 0;
        }
        (self.total_cost_usd * 1_000_000.0).round() as u64
    }

    /// 缓存命中率十分位整数（`0..=1000` 表示 `0.0%..=100.0%`）。
    #[must_use]
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub fn cache_hit_pct_x10(&self) -> u16 {
        (self.cache_hit_ratio_pct() * 10.0).round() as u16
    }
}

#[derive(Debug, Clone)]
struct LocalOverridesCache {
    path: PathBuf,
    mtime_ns: u128,
    len: u64,
    overrides: HashMap<String, ModelSpec>,
}

static LOCAL_OVERRIDES: LazyLock<RwLock<Option<LocalOverridesCache>>> =
    LazyLock::new(|| RwLock::new(None));

/// 本地 `~/.minicoding/models.json` 最大允许体积（8 MiB，C-07 防异常巨文件 OOM）。
const MAX_MODELS_JSON_BYTES: usize = 8 * 1024 * 1024;

fn stat_models_json() -> Option<(PathBuf, u128, u64)> {
    let home = crate::paths::minicoding_home().ok()?;
    let path = home.join("models.json").into_std_path_buf();
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_MODELS_JSON_BYTES as u64
    {
        return None;
    }
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    Some((path, mtime_ns, meta.len()))
}

fn read_local_overrides_from_disk(path: &std::path::Path) -> HashMap<String, ModelSpec> {
    let Ok(raw) = crate::util::read_file_bounded_utf8(path, MAX_MODELS_JSON_BYTES) else {
        return HashMap::new();
    };
    match serde_json::from_str::<HashMap<String, ModelSpec>>(&raw) {
        Ok(map) => map
            .into_iter()
            .map(|(k, v)| (k.trim().to_ascii_lowercase(), v))
            .collect(),
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "failed to parse local models.json overrides");
            HashMap::new()
        }
    }
}

/// 刷新进程内 `~/.minicoding/models.json` 模型目录缓存（供 `models sync` 热更新）。
pub fn reload_local_overrides() {
    let next = stat_models_json().map(|(path, mtime_ns, len)| {
        let overrides = read_local_overrides_from_disk(&path);
        LocalOverridesCache {
            path,
            mtime_ns,
            len,
            overrides,
        }
    });
    *LOCAL_OVERRIDES
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = next;
}

fn with_local_overrides<R>(f: impl FnOnce(&HashMap<String, ModelSpec>) -> R) -> R {
    let Some((path, mtime_ns, len)) = stat_models_json() else {
        return f(&HashMap::new());
    };
    {
        let guard = LOCAL_OVERRIDES
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(hit) = guard.as_ref()
            && hit.path == path
            && hit.mtime_ns == mtime_ns
            && hit.len == len
        {
            return f(&hit.overrides);
        }
    }
    let overrides = read_local_overrides_from_disk(&path);
    let result = f(&overrides);
    *LOCAL_OVERRIDES
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(LocalOverridesCache {
        path,
        mtime_ns,
        len,
        overrides,
    });
    result
}

/// 零堆分配 ASCII 忽略大小写前缀匹配（避免 3,000+ 条 `models.dev` 目录查表时产生数千次 String 分配）。
fn starts_with_ignore_ascii_case(haystack: &str, prefix: &str) -> bool {
    let hb = haystack.as_bytes();
    let pb = prefix.as_bytes();
    hb.len() >= pb.len() && hb[..pb.len()].eq_ignore_ascii_case(pb)
}

/// 按模型名查询规格：优先本地 `~/.minicoding/models.json`，其次内置主流模型目录。
#[must_use]
pub fn lookup_model(model: &str) -> Option<ModelSpec> {
    with_local_overrides(|overrides| lookup_model_with_overrides(model, overrides))
}

/// 带显式覆盖表的纯函数查询（便于确定性单元测试）。
#[must_use]
pub fn lookup_model_with_overrides<S: std::hash::BuildHasher>(
    model: &str,
    overrides: &HashMap<String, ModelSpec, S>,
) -> Option<ModelSpec> {
    let lower = model.trim().to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(&lower);

    // 1. 精确命中覆盖表（O(1) 哈希查找；对未归一化外部 map 补充大小写不敏感精确匹配）
    if let Some(spec) = overrides.get(&lower).or_else(|| overrides.get(base)) {
        return Some(spec.clone());
    }
    // 2. 前缀命中覆盖表（零堆分配按最长前缀优先）
    if let Some((_, spec)) = overrides
        .iter()
        .filter(|(k, _)| {
            starts_with_ignore_ascii_case(&lower, k) || starts_with_ignore_ascii_case(base, k)
        })
        .max_by_key(|(k, _)| k.len())
    {
        return Some(spec.clone());
    }

    // 3. 内置模型能力与价格目录
    builtin_model_spec(base)
}

#[allow(clippy::too_many_lines)]
fn builtin_model_spec(base: &str) -> Option<ModelSpec> {
    // DeepSeek 系列（保守 64K 窗口，避免超窗 400）
    if base.starts_with("deepseek-reasoner") || base.starts_with("deepseek-r1") {
        return Some(ModelSpec {
            context_window: 64_000,
            max_output: 8_192,
            supports_vision: false,
            input_per_million: 0.55,
            output_per_million: 2.19,
            cache_read_per_million: 0.14,
            cache_write_per_million: 0.55,
        });
    }
    if base.starts_with("deepseek") {
        return Some(ModelSpec {
            context_window: 64_000,
            max_output: 8_192,
            supports_vision: false,
            input_per_million: 0.27,
            output_per_million: 1.10,
            cache_read_per_million: 0.07,
            cache_write_per_million: 0.27,
        });
    }
    // Qwen 本地 / 云端系列
    if base.starts_with("qwen") && base.contains("32b") {
        return Some(ModelSpec {
            context_window: 32_768,
            max_output: 8_192,
            supports_vision: false,
            input_per_million: 0.20,
            output_per_million: 0.60,
            cache_read_per_million: 0.05,
            cache_write_per_million: 0.20,
        });
    }
    if base.starts_with("qwen") {
        return Some(ModelSpec {
            context_window: 128_000,
            max_output: 8_192,
            supports_vision: false,
            input_per_million: 0.30,
            output_per_million: 1.20,
            cache_read_per_million: 0.06,
            cache_write_per_million: 0.30,
        });
    }
    // Anthropic Claude 系列
    if base.starts_with("claude-opus") || base.starts_with("claude-4-opus") {
        return Some(ModelSpec {
            context_window: 200_000,
            max_output: 32_000,
            supports_vision: true,
            input_per_million: 15.0,
            output_per_million: 75.0,
            cache_read_per_million: 1.50,
            cache_write_per_million: 18.75,
        });
    }
    if base.starts_with("claude-haiku") || base.starts_with("claude-3-5-haiku") {
        return Some(ModelSpec {
            context_window: 200_000,
            max_output: 8_192,
            supports_vision: true,
            input_per_million: 0.80,
            output_per_million: 4.00,
            cache_read_per_million: 0.08,
            cache_write_per_million: 1.00,
        });
    }
    if base.starts_with("claude") {
        return Some(ModelSpec {
            context_window: 200_000,
            max_output: 64_000,
            supports_vision: true,
            input_per_million: 3.00,
            output_per_million: 15.00,
            cache_read_per_million: 0.30,
            cache_write_per_million: 3.75,
        });
    }
    // OpenAI 系列（保守取 128K 对齐测试与低估安全策略）
    if base.starts_with("gpt-4o-mini") {
        return Some(ModelSpec {
            context_window: 128_000,
            max_output: 16_384,
            supports_vision: true,
            input_per_million: 0.15,
            output_per_million: 0.60,
            cache_read_per_million: 0.075,
            cache_write_per_million: 0.15,
        });
    }
    if base.starts_with("gpt-4o") || base.starts_with("gpt-4.1") {
        return Some(ModelSpec {
            context_window: 128_000,
            max_output: 16_384,
            supports_vision: true,
            input_per_million: 2.50,
            output_per_million: 10.00,
            cache_read_per_million: 1.25,
            cache_write_per_million: 2.50,
        });
    }
    if base.starts_with("o3") || base.starts_with("o4") || base.starts_with("o1") {
        return Some(ModelSpec {
            context_window: 128_000,
            max_output: 32_768,
            supports_vision: true,
            input_per_million: 2.00,
            output_per_million: 8.00,
            cache_read_per_million: 0.50,
            cache_write_per_million: 2.00,
        });
    }
    if base.starts_with("gpt-5") {
        return Some(ModelSpec {
            context_window: 128_000,
            max_output: 32_768,
            supports_vision: true,
            input_per_million: 1.25,
            output_per_million: 10.00,
            cache_read_per_million: 0.125,
            cache_write_per_million: 1.25,
        });
    }
    // Google Gemini 2.5 系列
    if base.starts_with("gemini-2.5-flash") {
        return Some(ModelSpec {
            context_window: 1_000_000,
            max_output: 65_536,
            supports_vision: true,
            input_per_million: 0.15,
            output_per_million: 0.60,
            cache_read_per_million: 0.0375,
            cache_write_per_million: 0.15,
        });
    }
    if base.starts_with("gemini-2.5") || base.starts_with("gemini-2") {
        return Some(ModelSpec {
            context_window: 1_000_000,
            max_output: 65_536,
            supports_vision: true,
            input_per_million: 1.25,
            output_per_million: 10.00,
            cache_read_per_million: 0.31,
            cache_write_per_million: 1.25,
        });
    }
    None
}

/// 已告警过的未知模型名集合（每模型仅进程内告警一次，避免主/摘要/子代理构造重复刷屏）。
static WARNED_UNKNOWN_MODELS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashSet<String>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashSet::new()));

/// 解析模型上下文窗口：优先 `MINICODING_CONTEXT_WINDOW` → 动态模型目录 → `fallback`。
#[must_use]
pub fn resolve_context_window(model: &str, fallback: usize) -> usize {
    resolve_context_window_with_override(model, None, fallback)
}

/// 解析模型上下文窗口（支持显式运行期覆盖，如 `OLLAMA_NUM_CTX`）：
/// 优先级 `MINICODING_CONTEXT_WINDOW` > `explicit_override` > 动态模型目录 > `fallback`。
#[must_use]
pub fn resolve_context_window_with_override(
    model: &str,
    explicit_override: Option<usize>,
    fallback: usize,
) -> usize {
    if let Ok(env_val) = std::env::var("MINICODING_CONTEXT_WINDOW")
        && let Ok(n) = env_val.trim().parse::<usize>()
        && n > 0
    {
        return n;
    }
    if let Some(n) = explicit_override.filter(|&n| n > 0) {
        return n;
    }
    if let Some(spec) = lookup_model(model) {
        return spec.context_window;
    }
    let should_warn = WARNED_UNKNOWN_MODELS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(model.to_string());
    if should_warn {
        tracing::warn!(
            model = %model,
            window = fallback,
            "model not found in catalog; using conservative default window (set MINICODING_CONTEXT_WINDOW or ~/.minicoding/models.json to override)"
        );
    }
    fallback
}

/// 按模型目录定价估算单次调用的美元成本；未知模型返回 `0.0`。
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn estimate_usage_cost_usd(model: &str, usage: &Usage) -> f64 {
    let Some(spec) = lookup_model(model) else {
        return 0.0;
    };
    let cached_read = usage.cache_read.unwrap_or(0);
    let cached_write = usage.cache_write.unwrap_or(0);
    // `Usage.input_tokens` 为跨 Provider 统一总输入口径（含 cache_read 与 cache_write），
    // 故未命中输入 = input_tokens - cache_read - cache_write。
    let uncached_input = usage
        .input_tokens
        .saturating_sub(cached_read)
        .saturating_sub(cached_write);

    let input_cost = (uncached_input as f64) * spec.input_per_million / 1_000_000.0;
    let output_cost = (usage.output_tokens as f64) * spec.output_per_million / 1_000_000.0;
    let cache_read_cost = (cached_read as f64) * spec.cache_read_per_million / 1_000_000.0;
    let cache_write_cost = (cached_write as f64) * spec.cache_write_per_million / 1_000_000.0;
    input_cost + output_cost + cache_read_cost + cache_write_cost
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;

    #[test]
    fn catalog_resolves_major_families_and_overrides() {
        assert_eq!(
            lookup_model("deepseek-chat").unwrap().context_window,
            64_000
        );
        assert_eq!(
            lookup_model("qwen2.5-32b-instruct").unwrap().context_window,
            32_768
        );
        assert_eq!(
            lookup_model("claude-sonnet-4-20250514")
                .unwrap()
                .context_window,
            200_000
        );
        assert_eq!(lookup_model("gpt-4o").unwrap().context_window, 128_000);
        assert_eq!(
            lookup_model("gemini-2.5-pro").unwrap().context_window,
            1_000_000
        );

        let mut custom = HashMap::new();
        custom.insert(
            "my-local-model".to_string(),
            ModelSpec {
                context_window: 16_384,
                max_output: 2_048,
                supports_vision: false,
                input_per_million: 0.0,
                output_per_million: 0.0,
                cache_read_per_million: 0.0,
                cache_write_per_million: 0.0,
            },
        );
        assert_eq!(
            lookup_model_with_overrides("my-local-model", &custom)
                .unwrap()
                .context_window,
            16_384
        );
    }

    #[test]
    fn session_cost_tracks_cache_hit_and_usd() {
        let mut stats = SessionCostStats::default();
        stats.record_usage(
            "claude-sonnet-4",
            &Usage {
                input_tokens: 100_000,
                output_tokens: 10_000,
                cache_read: Some(80_000),
                cache_write: None,
            },
        );
        // Uncached input: 20k * $3/M = $0.06; cache read: 80k * $0.30/M = $0.024; output: 10k * $15/M = $0.15 -> $0.234
        assert!((stats.total_cost_usd - 0.234).abs() < 1e-6);
        assert!((stats.cache_hit_ratio_pct() - 80.0).abs() < 1e-6);
        assert_eq!(stats.cost_usd_micros(), 234_000);
        assert_eq!(stats.cache_hit_pct_x10(), 800);

        // Unified total input with both cache_read and cache_write (Anthropic normalized semantics):
        // total_input = 100k = 10k uncached + 70k cache_read + 20k cache_write
        // cost = 10k*$3/M ($0.03) + 70k*$0.30/M ($0.021) + 20k*$3.75/M ($0.075) + 0 = $0.126
        let mut child = SessionCostStats::default();
        child.record_usage(
            "claude-sonnet-4",
            &Usage {
                input_tokens: 100_000,
                output_tokens: 0,
                cache_read: Some(70_000),
                cache_write: Some(20_000),
            },
        );
        assert!((child.total_cost_usd - 0.126).abs() < 1e-6);
        assert!((child.cache_hit_ratio_pct() - 70.0).abs() < 1e-6);

        stats.merge(&child);
        assert_eq!(stats.llm_calls, 2);
        assert_eq!(stats.input_tokens, 200_000);
        assert_eq!(stats.cache_read_tokens, 150_000);
        assert_eq!(stats.cache_write_tokens, 20_000);
        assert!((stats.total_cost_usd - 0.360).abs() < 1e-6);
        assert_eq!(stats.cost_usd_micros(), 360_000);
        assert_eq!(stats.cache_hit_pct_x10(), 750);
    }
}
