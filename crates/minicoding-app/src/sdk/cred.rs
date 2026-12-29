//! 凭证读取（自 cli/cred.rs 迁移 `load_api_key`；store/delete CLI UX 留在 cli）。
//!
//! 优先级：OS keyring → 文件 fallback `~/.minicoding/credentials`(0600)。
//! env/CLI 参数由 builder 直接处理，不经本模块。详见 `security.md` §6。

use anyhow::{Context, Result};
use camino::Utf8PathBuf;
use minicoding_core::paths;
// keyring service/account 常量下沉 core
// （`minicoding_core::util`）——四处私有复制曾靠注释维持一致性，一处改名即
// 静默 split-brain。KEYRING_SERVICE/KEYRING_ACCOUNT 经下方 use 引入。
#[cfg(feature = "cred-keyring")]
use minicoding_core::util::{KEYRING_ACCOUNT, KEYRING_SERVICE};
use std::fs;

/// 从 keyring 或文件 fallback 加载 API key。
///
/// 优先尝试 OS keyring；失败时降级到 `~/.minicoding/credentials` 文件。
/// 两者均不可用且无 env 兜底时返回 `None`，由调用方决定是否报错。
///
/// # Errors
/// 仅在文件 fallback 存在但读取失败（IO 错误、权限错误）时返回错误；
/// keyring 不可用或文件不存在均返回 `Ok(None)`。
pub fn load_api_key() -> Result<Option<String>> {
    // 1. 尝试 OS keyring
    match try_keyring_get() {
        Ok(Some(key)) => {
            tracing::debug!("api key 从 OS keyring 加载");
            return Ok(Some(key));
        }
        Ok(None) => {
            tracing::debug!("OS keyring 中无 minicoding 凭证");
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                "OS keyring 不可用，降级到文件 fallback（C-04）"
            );
        }
    }

    // 2. 文件 fallback
    load_api_key_from_file()
}

/// 仅从文件 fallback 加载 API key（不查 keyring，测试用；拒绝符号链接与超 16 KiB 文件，C-04/C-07）。
///
/// # Errors
/// 文件存在但为符号链接、超限或读取失败时返回错误；文件不存在返回 `Ok(None)`。
pub fn load_api_key_from_file() -> Result<Option<String>> {
    const MAX_CRED_FILE_BYTES: u64 = 16 * 1024;
    let path = credentials_file_path()?;
    let meta = match fs::symlink_metadata(path.as_std_path()) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(anyhow::Error::new(e))
                .with_context(|| format!("检查 credentials 元数据失败: {path}"));
        }
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        anyhow::bail!("refusing to read symlink or non-regular credentials file: {path}");
    }
    if meta.len() > MAX_CRED_FILE_BYTES {
        anyhow::bail!(
            "credentials file exceeds {MAX_CRED_FILE_BYTES} bytes limit ({} bytes): {path}",
            meta.len()
        );
    }
    let raw = minicoding_core::util::read_file_strict_bounded_utf8(
        path.as_std_path(),
        usize::try_from(MAX_CRED_FILE_BYTES).unwrap_or(16 * 1024),
    )
    .with_context(|| format!("读取 credentials 文件失败: {path}"))?;
    let key = raw.trim().to_string();
    if key.is_empty() {
        return Ok(None);
    }
    tracing::debug!("api key 从文件 fallback 加载");
    Ok(Some(key))
}

/// 从 OS keyring 读取 API key。
///
/// 返回 `Ok(None)` 表示 keyring 可用但无对应 entry；
/// 返回 `Err` 表示 keyring 不可用（应降级到文件 fallback）。
#[cfg(feature = "cred-keyring")]
fn try_keyring_get() -> Result<Option<String>> {
    let entry =
        keyring::Entry::new(KEYRING_SERVICE, KEYRING_ACCOUNT).context("创建 keyring entry 失败")?;
    match entry.get_password() {
        Ok(key) => Ok(Some(key)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(anyhow::anyhow!("keyring get 失败: {e}")),
    }
}

/// 文件 fallback 路径：`~/.minicoding/credentials`（0600 权限）。
fn credentials_file_path() -> Result<Utf8PathBuf> {
    Ok(paths::minicoding_home()?.join("credentials"))
}

/// `cred-keyring` feature 关闭时的桩：直接报告不可用，调用方落到文件 fallback。
#[cfg(not(feature = "cred-keyring"))]
fn try_keyring_get() -> Result<Option<String>> {
    Ok(None)
}

/// 统一解析当前请求/子命令应使用的有效 API Key（单一事实源，C-04 环回防泄密）：
///
/// - 当 `effective_base` 为本机环回端点（如本地 vLLM / LM Studio）时：
///   - 绝不继承远端 `config.toml` 密钥；
///   - 绝不继承未指向环回的宿主环境变量 `OPENAI_API_KEY`（`clap` `env = "OPENAI_API_KEY"` 自动回填场景）；
///   - 绝不回退读取 OS Keyring / `~/.minicoding/credentials`；
///   - 仅保留用户显式传入且异于宿主云端 `OPENAI_API_KEY` 的 CLI `--api-key`。
/// - 非环回远端端点按 `explicit_override > file_key > (allow_keyring ? load_api_key() : "")` 解析，
///   并自动展开可能残留的 `env:<VAR>` 引用。
#[must_use]
pub fn resolve_effective_api_key(
    explicit_override: Option<&str>,
    effective_base: &str,
    file_base: &str,
    file_key: &str,
    allow_keyring: bool,
) -> String {
    let env_api_key = std::env::var("OPENAI_API_KEY").ok();
    let env_base_is_loopback = std::env::var("OPENAI_API_BASE")
        .is_ok_and(|b| minicoding_providers::is_loopback_api_base(&b));
    resolve_effective_api_key_with(
        explicit_override,
        effective_base,
        file_base,
        file_key,
        env_api_key.as_deref(),
        env_base_is_loopback,
        || {
            if allow_keyring {
                load_api_key().ok().flatten().unwrap_or_default()
            } else {
                String::new()
            }
        },
    )
}

fn expand_env_key_ref(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(var) = trimmed.strip_prefix("env:") {
        return std::env::var(var.trim()).unwrap_or_default();
    }
    trimmed.to_string()
}

fn resolve_effective_api_key_with<F>(
    explicit_override: Option<&str>,
    effective_base: &str,
    file_base: &str,
    file_key: &str,
    env_api_key: Option<&str>,
    env_base_is_loopback: bool,
    keyring_loader: F,
) -> String
where
    F: FnOnce() -> String,
{
    let target_is_loopback = minicoding_providers::is_loopback_api_base(effective_base);
    let file_was_remote = !minicoding_providers::is_loopback_api_base(file_base);
    match explicit_override.filter(|k| !k.trim().is_empty()) {
        Some(k) if target_is_loopback && !env_base_is_loopback && env_api_key == Some(k) => {
            String::new()
        }
        Some(k) => expand_env_key_ref(k),
        None if target_is_loopback => {
            if file_was_remote {
                String::new()
            } else {
                expand_env_key_ref(file_key)
            }
        }
        None if !file_key.trim().is_empty() => expand_env_key_ref(file_key),
        None => keyring_loader(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;

    #[test]
    fn resolve_effective_api_key_blocks_cloud_env_and_keyring_on_loopback() {
        // 1. CLI clap inherited cloud OPENAI_API_KEY while targeting local loopback -> stripped
        let k = resolve_effective_api_key_with(
            Some("sk-cloud-123"),
            "http://127.0.0.1:8000/v1",
            "https://api.openai.com/v1",
            "sk-file-cloud",
            Some("sk-cloud-123"),
            false,
            || "sk-keyring-cloud".to_string(),
        );
        assert!(
            k.is_empty(),
            "must strip inherited cloud key on loopback: {k}"
        );

        // 2. Local config with empty key + cloud key in keyring -> must NOT hit keyring
        let k2 = resolve_effective_api_key_with(
            None,
            "http://localhost:11434/v1",
            "http://localhost:11434/v1",
            "",
            None,
            false,
            || "sk-keyring-cloud".to_string(),
        );
        assert!(
            k2.is_empty(),
            "must not load keyring key for loopback: {k2}"
        );

        // 3. Explicit CLI key distinct from cloud env key on loopback -> preserved
        let k3 = resolve_effective_api_key_with(
            Some("local-vllm-token"),
            "http://127.0.0.1:8000/v1",
            "https://api.openai.com/v1",
            "",
            Some("sk-cloud-123"),
            false,
            || "sk-keyring-cloud".to_string(),
        );
        assert_eq!(k3, "local-vllm-token");

        // 4. Remote target falls back to file key, then keyring
        let k4 = resolve_effective_api_key_with(
            None,
            "https://api.openai.com/v1",
            "https://api.openai.com/v1",
            "",
            None,
            false,
            || "sk-keyring-cloud".to_string(),
        );
        assert_eq!(k4, "sk-keyring-cloud");
    }
}
