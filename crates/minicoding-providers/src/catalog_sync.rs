//! 动态模型能力与定价目录同步（`models.dev` JSON 解析与落盘，零额外依赖复用共享 HTTP Client）。

use std::collections::{BTreeMap, HashMap};

use minicoding_core::model::LlmError;
use minicoding_core::provider::ModelSpec;
use serde_json::Value;

/// 默认社区模型目录端点（兼容 `models.dev` 开放 JSON 结构）。
pub const DEFAULT_MODELS_CATALOG_URL: &str = "https://models.dev/api.json";

/// 最大响应体积上限（16 MiB，防恶意超大响应 OOM，C-07）。
const MAX_CATALOG_BYTES: usize = 16 * 1024 * 1024;
/// 远端目录拉取总墙钟超时（30s，防慢速流无限挂起，C-07）。
const CATALOG_FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// 校验目录同步 URL：仅放行 `http`/`https`，复用 `minicoding_core::util::net` 单一事实源拦截云元数据、链路本地/未指定/多播及 IPv6 隧道封装（防 SSRF）。
fn validate_catalog_url(raw: &str) -> Result<reqwest::Url, LlmError> {
    let parsed = reqwest::Url::parse(raw)
        .map_err(|e| LlmError::Config(format!("invalid catalog URL `{raw}`: {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(LlmError::Config(format!(
            "unsupported catalog URL scheme `{}` (only http/https allowed)",
            parsed.scheme()
        )));
    }
    let Some(host_raw) = parsed.host_str() else {
        return Err(LlmError::Config("catalog URL missing host".to_string()));
    };
    let host_unbracketed = host_raw
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host_raw);
    let restricted = if let Ok(ip) = host_unbracketed.parse::<std::net::IpAddr>() {
        minicoding_core::util::is_blocked_gateway_ip(ip)
    } else {
        let d = host_raw.trim_end_matches('.');
        d.is_empty()
            || d.eq_ignore_ascii_case("metadata")
            || minicoding_core::util::is_cloud_metadata_host(d)
    };
    if restricted {
        return Err(LlmError::Config(format!(
            "refusing to fetch catalog from restricted host `{}`",
            parsed.host_str().unwrap_or_default()
        )));
    }
    Ok(parsed)
}

/// 同步结果统计。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogSyncReport {
    pub total_models: usize,
    pub added_or_updated: usize,
    pub target_path: String,
}

/// 从 `models.dev` 风格 JSON 载荷解析 `model_id -> ModelSpec` 映射表。
///
/// 兼容结构：
/// - 顶层 `{ "<provider_id>": { "models": { "<model_id>": { "limit": { "context", "output" }, "cost": { "input", "output", "cache_read", "cache_write" }, "modalities": { "input": ["text", "image"] } } } } }`；
/// - 以及扁平 `HashMap<String, ModelSpec>`（直接自定义 JSON 镜像）。
#[must_use]
pub fn parse_models_dev_payload(
    raw: &str,
    provider_filter: Option<&str>,
) -> BTreeMap<String, ModelSpec> {
    let Ok(root) = serde_json::from_str::<Value>(raw) else {
        return BTreeMap::new();
    };
    let Some(obj) = root.as_object() else {
        return BTreeMap::new();
    };

    // 1. 若本身已经是 flat `ModelSpec` 映射表（先 O(1) 探测首项字段，避免对 16 MiB models.dev DOM 做整树 clone）
    let looks_flat = obj.values().next().is_some_and(|v| {
        v.get("context_window")
            .and_then(Value::as_u64)
            .is_some_and(|n| n > 0)
    });
    if looks_flat
        && let Ok(flat) = serde_json::from_str::<HashMap<String, ModelSpec>>(raw)
        && !flat.is_empty()
        && flat.values().any(|s| s.context_window > 0)
    {
        return flat.into_iter().collect();
    }

    let filter_lower = provider_filter.map(str::to_ascii_lowercase);
    let mut out = BTreeMap::new();

    for (provider_id, provider_val) in obj {
        if let Some(ref wanted) = filter_lower
            && !provider_id.eq_ignore_ascii_case(wanted)
        {
            continue;
        }
        let Some(models_obj) = provider_val.get("models").and_then(Value::as_object) else {
            continue;
        };
        for (model_id, mval) in models_obj {
            if let Some(spec) = parse_single_model_entry(mval) {
                let normalized_id = model_id.trim().to_ascii_lowercase();
                if !normalized_id.is_empty() {
                    out.insert(normalized_id, spec);
                }
            }
        }
    }

    out
}

fn parse_single_model_entry(val: &Value) -> Option<ModelSpec> {
    let limit = val.get("limit")?;
    let context_window = limit
        .get("context")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())?;
    if context_window == 0 {
        return None;
    }
    let max_output = limit
        .get("output")
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
        .filter(|&n| n > 0)
        .unwrap_or(8_192);

    let supports_vision = val
        .get("modalities")
        .and_then(|m| m.get("input"))
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .any(|s| s.eq_ignore_ascii_case("image"))
        })
        || val
            .get("attachment")
            .and_then(Value::as_bool)
            .unwrap_or(false);

    let cost = val.get("cost");
    let cost_f64 = |key: &str| -> f64 {
        cost.and_then(|c| c.get(key))
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(0.0)
    };

    Some(ModelSpec {
        context_window,
        max_output,
        supports_vision,
        input_per_million: cost_f64("input"),
        output_per_million: cost_f64("output"),
        cache_read_per_million: cost_f64("cache_read"),
        cache_write_per_million: cost_f64("cache_write"),
    })
}

/// 从远端 URL 拉取模型目录 JSON 并解析（受 16 MiB 体积上限约束）。
///
/// # Errors
/// 网络失败、非 2xx 状态或响应体超限时返回 `LlmError`。
pub async fn fetch_remote_catalog(
    url: &str,
    provider_filter: Option<&str>,
) -> Result<BTreeMap<String, ModelSpec>, LlmError> {
    use futures::StreamExt;

    let validated = validate_catalog_url(url)?;
    // 逐跳重定向 SSRF 防护：每跳重新校验目标 URL（最多 5 跳），防止 302 跳转至云元数据服务（169.254.169.254）
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.error("too many catalog redirects (max 5)");
            }
            if let Err(e) = validate_catalog_url(attempt.url().as_str()) {
                return attempt.error(e.to_string());
            }
            attempt.follow()
        }))
        .build()
        .map_err(|e| LlmError::Network(format!("build catalog http client failed: {e}")))?;
    let fetch_fut = async {
        let resp = client
            .get(validated)
            .header(
                reqwest::header::USER_AGENT,
                concat!("minicoding/", env!("CARGO_PKG_VERSION")),
            )
            .send()
            .await
            .map_err(|e| LlmError::Network(format!("fetch catalog failed: {e}")))?;

        let status = resp.status();
        if !status.is_success() {
            return Err(LlmError::Server {
                status: status.as_u16(),
                body: format!("catalog endpoint returned HTTP {status}"),
            });
        }

        let mut stream = resp.bytes_stream();
        let mut buf = Vec::new();
        while let Some(chunk) = stream.next().await {
            let bytes = chunk.map_err(|e| LlmError::Network(e.to_string()))?;
            if buf.len().saturating_add(bytes.len()) > MAX_CATALOG_BYTES {
                return Err(LlmError::Parse(format!(
                    "catalog payload exceeds {} MiB limit",
                    MAX_CATALOG_BYTES / (1024 * 1024)
                )));
            }
            buf.extend_from_slice(&bytes);
        }

        let raw = String::from_utf8(buf).map_err(|e| LlmError::Parse(e.to_string()))?;
        let parsed = parse_models_dev_payload(&raw, provider_filter);
        if parsed.is_empty() {
            return Err(LlmError::Parse(
                "no valid model entries parsed from catalog response".to_string(),
            ));
        }
        Ok(parsed)
    };
    tokio::time::timeout(CATALOG_FETCH_TIMEOUT, fetch_fut)
        .await
        .map_err(|_| LlmError::Timeout(CATALOG_FETCH_TIMEOUT))?
}

/// 将解析出的模型规格合并写入 `~/.minicoding/models.json`（原子写盘 + `0600` 权限）。
///
/// # Errors
/// 目录不可用、序列化失败或写盘失败时返回 `LlmError`。
pub fn merge_and_save_local_models(
    incoming: &BTreeMap<String, ModelSpec>,
    preserve_existing_custom: bool,
) -> Result<CatalogSyncReport, LlmError> {
    let home = minicoding_core::paths::minicoding_home()
        .map_err(|e| LlmError::Config(format!("resolve minicoding home failed: {e}")))?;
    minicoding_core::paths::ensure_private_dir(&home)
        .map_err(|e| LlmError::Config(format!("create minicoding home failed: {e}")))?;
    let target = home.join("models.json");
    if let Ok(meta) = std::fs::symlink_metadata(target.as_std_path())
        && meta.file_type().is_symlink()
    {
        return Err(LlmError::Config(format!(
            "refusing to overwrite symlink models.json: {target}"
        )));
    }
    if let Ok(meta) = std::fs::symlink_metadata(target.as_std_path())
        && meta.file_type().is_symlink()
    {
        return Err(LlmError::Config(format!(
            "refusing to overwrite symlink models.json: {target}"
        )));
    }

    let mut merged: BTreeMap<String, ModelSpec> = if preserve_existing_custom
        && let Ok(meta) = std::fs::symlink_metadata(target.as_std_path())
        && !meta.file_type().is_symlink()
        && meta.is_file()
        && meta.len() <= MAX_CATALOG_BYTES as u64
        && let Ok(existing_raw) =
            minicoding_core::util::read_file_bounded_utf8(target.as_std_path(), MAX_CATALOG_BYTES)
        && let Ok(existing_map) = serde_json::from_str::<BTreeMap<String, ModelSpec>>(&existing_raw)
    {
        existing_map
    } else {
        BTreeMap::new()
    };

    let mut added_or_updated = 0usize;
    for (k, v) in incoming {
        if merged.get(k) != Some(v) {
            added_or_updated += 1;
        }
        merged.insert(k.clone(), v.clone());
    }

    let serialized = serde_json::to_string_pretty(&merged)
        .map_err(|e| LlmError::Parse(format!("serialize models.json failed: {e}")))?;
    minicoding_core::util::fs_private::write_private(target.as_std_path(), serialized.as_bytes())
        .map_err(|e| LlmError::Config(format!("write models.json failed: {e}")))?;
    minicoding_core::provider::reload_local_overrides();

    Ok(CatalogSyncReport {
        total_models: merged.len(),
        added_or_updated,
        target_path: target.to_string(),
    })
}

/// 单次 `/models` 端点探测最大响应体上限（2 MiB，防恶意超大响应 OOM，C-07）。
const MAX_PROBE_MODELS_BYTES: usize = 2 * 1024 * 1024;

/// 解析 `OpenAI` 兼容 `/v1/models`（`{ "data": [{ "id": "..." }] }`）或 Ollama 风格
/// `{ "models": [{ "name" | "id": "..." }] }` 响应，返回去重且字典序排序的模型 ID 列表。
#[must_use]
pub fn parse_openai_models_response(raw: &str) -> Vec<String> {
    let Ok(root) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let mut ids = std::collections::BTreeSet::new();
    if let Some(arr) = root.get("data").and_then(Value::as_array) {
        for item in arr {
            if let Some(id) = item
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                ids.insert(id.to_string());
            }
        }
    }
    if ids.is_empty()
        && let Some(arr) = root.get("models").and_then(Value::as_array)
    {
        for item in arr {
            if let Some(id) = item
                .get("id")
                .or_else(|| item.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                ids.insert(id.to_string());
            }
        }
    }
    ids.into_iter().collect()
}

/// 探测任意 `OpenAI` 兼容网关（云端或本机环回 Ollama/vLLM）的 `GET <api_base>/models` 端点，
/// 返回当前可用模型 ID 列表（受短超时、2 MiB 响应上限与逐跳 SSRF 校验保护，C-04/C-07）。
///
/// # Errors
/// URL 非法、网络/超时失败、HTTP 非 2xx 或响应体超限时返回 `LlmError`。
pub async fn probe_openai_models(
    api_base: &str,
    api_key: &str,
    timeout: std::time::Duration,
) -> Result<Vec<String>, LlmError> {
    use futures::StreamExt;

    let trimmed = api_base.trim().trim_end_matches('/');
    let models_url = if trimmed.ends_with("/models") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/models")
    };
    let validated = validate_catalog_url(&models_url)?;
    let origin_is_loopback = crate::is_loopback_api_base(&models_url);
    let client = reqwest::Client::builder()
        .connect_timeout(timeout.min(std::time::Duration::from_secs(5)))
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= 3 {
                return attempt.error("too many redirects probing /models (max 3)");
            }
            if let Err(e) = validate_catalog_url(attempt.url().as_str()) {
                return attempt.error(e.to_string());
            }
            if !origin_is_loopback && crate::is_loopback_api_base(attempt.url().as_str()) {
                return attempt.error("refusing redirect from remote host to loopback /models");
            }
            attempt.follow()
        }))
        .build()
        .map_err(|e| LlmError::Network(format!("build models probe client failed: {e}")))?;

    let mut req = client.get(validated).header(
        reqwest::header::USER_AGENT,
        concat!("minicoding/", env!("CARGO_PKG_VERSION")),
    );
    let key = api_key.trim();
    if !key.is_empty() {
        req = req.bearer_auth(key);
    }

    let fetch_fut = async {
        let resp = req
            .send()
            .await
            .map_err(|e| LlmError::Network(format!("probe /models failed: {e}")))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(LlmError::Server {
                status: status.as_u16(),
                body: format!("GET /models returned HTTP {status}"),
            });
        }
        let mut stream = resp.bytes_stream();
        let mut buf = Vec::new();
        while let Some(chunk) = stream.next().await {
            let bytes = chunk.map_err(|e| LlmError::Network(e.to_string()))?;
            if buf.len().saturating_add(bytes.len()) > MAX_PROBE_MODELS_BYTES {
                return Err(LlmError::Parse(
                    "/models response exceeds 2 MiB limit".to_string(),
                ));
            }
            buf.extend_from_slice(&bytes);
        }
        let raw = String::from_utf8(buf).map_err(|e| LlmError::Parse(e.to_string()))?;
        Ok(parse_openai_models_response(&raw))
    };

    tokio::time::timeout(timeout, fetch_fut)
        .await
        .map_err(|_| LlmError::Timeout(timeout))?
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;

    #[test]
    fn parses_models_dev_nested_schema_and_provider_filter() {
        let sample = r#"{
            "openai": {
                "models": {
                    "gpt-5-mini": {
                        "limit": { "context": 400000, "output": 128000 },
                        "cost": { "input": 0.25, "output": 2.0, "cache_read": 0.025 },
                        "modalities": { "input": ["text", "image"] }
                    }
                }
            },
            "deepseek": {
                "models": {
                    "deepseek-v3.2": {
                        "limit": { "context": 128000, "output": 8192 },
                        "cost": { "input": 0.28, "output": 0.42, "cache_read": 0.028 },
                        "modalities": { "input": ["text"] }
                    }
                }
            }
        }"#;

        let all = parse_models_dev_payload(sample, None);
        assert_eq!(all.len(), 2);
        let gpt = all.get("gpt-5-mini").expect("gpt-5-mini");
        assert_eq!(gpt.context_window, 400_000);
        assert_eq!(gpt.max_output, 128_000);
        assert!(gpt.supports_vision);
        assert!((gpt.input_per_million - 0.25).abs() < 1e-9);

        let ds_only = parse_models_dev_payload(sample, Some("deepseek"));
        assert_eq!(ds_only.len(), 1);
        let ds = ds_only.get("deepseek-v3.2").expect("deepseek-v3.2");
        assert!(!ds.supports_vision);
        assert_eq!(ds.context_window, 128_000);
    }

    #[test]
    fn validate_catalog_url_blocks_non_http_and_metadata_hosts() {
        assert!(validate_catalog_url("https://models.dev/api.json").is_ok());
        assert!(validate_catalog_url("http://127.0.0.1:8080/models.json").is_ok());
        assert!(validate_catalog_url("file:///etc/passwd").is_err());
        assert!(validate_catalog_url("http://169.254.169.254/latest/meta-data").is_err());
        assert!(validate_catalog_url("http://[::ffff:169.254.169.254]/").is_err());
        assert!(validate_catalog_url("http://[64:ff9b::169.254.169.254]/").is_err());
        assert!(validate_catalog_url("http://[2002:a9fe:a9fe::1]/").is_err());
        assert!(validate_catalog_url("http://224.0.0.1/").is_err());
        assert!(validate_catalog_url("http://metadata.google.internal/").is_err());
        assert!(validate_catalog_url("http://sub.metadata.google.internal/").is_err());
    }

    #[test]
    fn parse_openai_models_response_supports_openai_and_ollama_shapes() {
        let openai = r#"{"object":"list","data":[{"id":"gpt-5"},{"id":"gpt-4o"},{"id":"gpt-5"},{"id":" "}]}"#;
        assert_eq!(
            parse_openai_models_response(openai),
            vec!["gpt-4o".to_string(), "gpt-5".to_string()]
        );

        let ollama = r#"{"models":[{"name":"qwen2.5-coder:14b"},{"name":"llama3.3:70b"}]}"#;
        assert_eq!(
            parse_openai_models_response(ollama),
            vec!["llama3.3:70b".to_string(), "qwen2.5-coder:14b".to_string()]
        );
    }
}
