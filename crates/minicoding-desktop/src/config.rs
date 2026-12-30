//! 桌面端配置管理：读写 `~/.minicoding/config.toml` + OS keyring（C-04）。
//!
//! 安装包用户无 CLI，通过 Tauri invoke 命令读写配置：
//! - 非敏感配置（`api_base`/`model`/`provider`/`name`）→ `config.toml`
//! - API key → OS keyring（与 CLI `cred.rs` 共享 `KEYRING_SERVICE`，C-04 凭证不落明文）
//!
//! sidecar 启动时由 [`crate::sidecar`] 读取此模块的配置 + keyring，通过 CLI 参数
//! 传给 `minicoding serve`（内存传递，不下传 env，C-04）。
//!
//! 详见 `docs/security.md`。

use anyhow::{Context, Result};
use minicoding_core::config::{ProviderConfig, load_config};
use minicoding_core::paths;
use minicoding_core::util::fs_private::write_private;

// keyring service/account 常量下沉 core 单一
// 事实来源（desktop/CLI/server/sdk 四端读写同一 entry）。
#[cfg(feature = "desktop")]
use minicoding_core::util::{KEYRING_ACCOUNT, KEYRING_SERVICE};

static DESKTOP_TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// 串行化桌面端对 `~/.minicoding/config.toml` 的读-改-写，防止并发保存 provider/context 竞态覆盖。
static CONFIG_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn ensure_not_symlink(path: &std::path::Path) -> Result<()> {
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        anyhow::bail!("安全策略拒绝覆盖符号链接配置文件: {}", path.display());
    }
    Ok(())
}

/// 剥离明文 API key，仅允许保留 `env:<VAR>` 环境变量引用（C-04：绝不向 `config.toml` 落盘明文密钥）。
fn sanitize_config_api_key(key: &mut String) {
    let trimmed = key.trim();
    if let Some(var) = trimmed.strip_prefix("env:")
        && !var.trim().is_empty()
        && !var.chars().any(char::is_control)
    {
        *key = format!("env:{}", var.trim());
    } else {
        key.clear();
    }
}

fn sanitize_optional_config_api_key(key: &mut Option<String>) {
    if let Some(val) = key.as_mut() {
        sanitize_config_api_key(val);
        if val.is_empty() {
            *key = None;
        }
    }
}

fn unique_tmp_path(target: &camino::Utf8Path) -> camino::Utf8PathBuf {
    let seq = DESKTOP_TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    camino::Utf8PathBuf::from(format!(
        "{}.{}.{}.tmp",
        target.as_str(),
        std::process::id(),
        seq
    ))
}

/// 读取 provider 配置（从 `~/.minicoding/config.toml`）。
///
/// 配置文件不存在时返回默认值（`openai` + `https://api.openai.com/v1`）。
///
/// # Errors
/// 配置文件存在但解析失败且无 last-known-good 回退时返回错误。
pub fn get_provider_config() -> Result<ProviderConfig> {
    let config = load_config().map_err(|e| anyhow::anyhow!("加载配置失败: {e}"))?;
    Ok(config.provider)
}

/// 保存 provider 配置到 `~/.minicoding/config.toml`。
///
/// 读取现有完整配置（保留 `context`/`tools`/`hooks` 等其他段），替换 `[provider]` 段，
/// 原子写入（tmp + rename，避免崩溃导致配置文件损坏）。
///
/// **不写入 `api_key` 明文**：`ProviderConfig.api_key` 字段留空或用 `env:VAR` 语法，
/// 真实凭证由 [`store_api_key`] 写入 OS keyring（C-04）。
///
/// ** 防陈旧写**：`expected_revision` 为 `Some(x)` 时，若当前配置 `revision != x`
/// （其他客户端已抢先保存）拒绝写入并返回 `StaleWrite` 错误文本，不覆盖；保存成功后
/// `revision` 原子自增。`None` 表示无条件写（兼容旧调用方）。
///
/// # Errors
/// 配置文件序列化失败、IO 错误、revision 不匹配时返回错误。
pub fn save_provider_config(
    provider: ProviderConfig,
    expected_revision: Option<u64>,
) -> Result<()> {
    let _write_guard = CONFIG_WRITE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Fail closed if an existing config.toml cannot be parsed, avoiding silent wipe of other sections.
    let config_path = paths::config_path().context("无法确定配置文件路径")?;
    if let Some(parent) = config_path.parent()
        && !parent.as_str().is_empty()
    {
        ensure_not_symlink(parent.as_std_path())?;
    }
    ensure_not_symlink(config_path.as_std_path())?;
    let mut config = if config_path.exists() {
        load_config().map_err(|e| anyhow::anyhow!("加载配置失败（拒绝覆盖损坏文件）: {e}"))?
    } else {
        minicoding_core::config::RuntimeConfig::default()
    };
    if let Some(expected) = expected_revision
        && config.revision != expected
    {
        return Err(anyhow::anyhow!(
            "StaleWrite: 配置修订号不匹配（当前 {}，期望 {}），请刷新后重试",
            config.revision,
            expected
        ));
    }
    config.revision = config.revision.saturating_add(1);
    let mut provider = provider;
    sanitize_config_api_key(&mut provider.api_key);
    if let Some(small) = provider.small.as_mut() {
        sanitize_optional_config_api_key(&mut small.api_key);
    }
    for fb in &mut provider.fallbacks {
        sanitize_optional_config_api_key(&mut fb.api_key);
    }
    for role_cfg in provider.roles.values_mut() {
        sanitize_optional_config_api_key(&mut role_cfg.api_key);
    }
    config.provider = provider;

    if let Some(parent) = config_path.parent()
        && !parent.as_str().is_empty()
    {
        paths::ensure_private_dir(parent).with_context(|| format!("创建配置目录失败: {parent}"))?;
    }
    let serialized = toml::to_string_pretty(&config).context("序列化配置失败")?;
    // 原子写入（0600 权限 + 唯一临时文件名 + 失败清理）：防并发保存互相覆盖或残留 tmp
    let tmp = unique_tmp_path(&config_path);
    let write_res = write_private(tmp.as_std_path(), serialized.as_bytes())
        .with_context(|| format!("写入配置临时文件失败: {tmp}"))
        .and_then(|()| {
            std::fs::rename(&tmp, &config_path)
                .with_context(|| format!("rename 配置文件失败: {tmp} -> {config_path}"))
        });
    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write_res?;
    log::info!("provider 配置已保存: {config_path}");
    Ok(())
}

/// 从 OS keyring 加载 API key（与 CLI `cred.rs` 共享 entry），不可用时降级到
/// `~/.minicoding/credentials` 文件 fallback（0600 权限）。
///
/// 返回 `Ok(None)` 表示 keyring 与文件均无 key；
/// 返回 `Err` 仅当文件存在但读取失败。
///
/// # Errors
/// 文件 fallback 存在但读取失败时返回错误。
#[cfg(feature = "desktop")]
pub fn load_api_key() -> Result<Option<String>> {
    // 1. 尝试 OS keyring
    let entry =
        keyring::Entry::new(KEYRING_SERVICE, KEYRING_ACCOUNT).context("创建 keyring entry 失败")?;
    match entry.get_password() {
        Ok(key) => return Ok(Some(key)),
        Err(keyring::Error::NoEntry) => {
            log::info!("OS keyring 中无 minicoding 凭证，尝试文件 fallback");
        }
        Err(e) => {
            log::warn!("OS keyring 不可用（{e}），降级到文件 fallback（C-04）");
        }
    }

    // 2. 文件 fallback：`~/.minicoding/credentials`（拒绝符号链接并限定 ≤16 KiB，与 sdk/cred.rs 一致）
    const MAX_CRED_FILE_BYTES: u64 = 16 * 1024;
    let home = minicoding_core::paths::minicoding_home().context("定位 MINICODING_HOME 失败")?;
    let path = home.join("credentials");
    let meta = match std::fs::symlink_metadata(path.as_std_path()) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("读取 credentials 元数据失败: {path}")),
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        anyhow::bail!("安全策略拒绝读取符号链接或非常规 credentials 文件: {path}");
    }
    if meta.len() > MAX_CRED_FILE_BYTES {
        anyhow::bail!("credentials 文件超过 {MAX_CRED_FILE_BYTES} 字节上限: {path}");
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
    log::info!("api key 从文件 fallback 加载");
    Ok(Some(key))
}

/// 写入 API key 到 OS keyring；若系统钥匙串不可用则降级写入 `~/.minicoding/credentials`（0600）。
///
/// 与 CLI `minicoding cred store` 及 `sdk/cred.rs` 共享同一存储协议与路径。
///
/// # Errors
/// keyring 与 0600 凭证文件降级写入均失败时返回错误。
#[cfg(feature = "desktop")]
pub fn store_api_key(key: &str) -> Result<()> {
    match keyring::Entry::new(KEYRING_SERVICE, KEYRING_ACCOUNT)
        .map_err(|e| anyhow::anyhow!("创建 keyring entry 失败: {e}"))
        .and_then(|entry| {
            entry
                .set_password(key)
                .map_err(|e| anyhow::anyhow!("keyring set 失败: {e}"))
        }) {
        Ok(()) => {
            // 若此前曾因 keyring 不可用落盘过明文 credentials 文件，keyring 恢复后清理陈旧明文副本（C-04）。
            if let Ok(home) = paths::minicoding_home() {
                let fallback = home.join("credentials");
                if fallback.exists() {
                    let _ = std::fs::remove_file(&fallback);
                }
            }
            log::info!("api key 已写入 OS keyring");
            Ok(())
        }
        Err(e) => {
            log::warn!("OS keyring 写入不可用（{e}），降级写入 0600 credentials 文件（C-04）");
            let home = paths::minicoding_home().context("定位 MINICODING_HOME 失败")?;
            ensure_not_symlink(home.as_std_path())?;
            paths::ensure_private_dir(&home)
                .with_context(|| format!("创建配置目录失败: {home}"))?;
            let path = home.join("credentials");
            ensure_not_symlink(path.as_std_path())?;
            let tmp = unique_tmp_path(&path);
            let write_res = write_private(tmp.as_std_path(), key.as_bytes())
                .with_context(|| format!("写入 credentials 临时文件失败: {tmp}"))
                .and_then(|()| {
                    std::fs::rename(&tmp, &path)
                        .with_context(|| format!("rename credentials 文件失败: {tmp} -> {path}"))
                });
            if write_res.is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            write_res?;
            log::info!("api key 已写入文件 fallback（0600）");
            Ok(())
        }
    }
}

/// 删除 keyring 与文件 fallback（`~/.minicoding/credentials`）中的 API key。
///
/// # Errors
/// 删除已存在的 credentials 文件失败时返回错误。
#[cfg(feature = "desktop")]
pub fn delete_api_key() -> Result<()> {
    if let Ok(entry) = keyring::Entry::new(KEYRING_SERVICE, KEYRING_ACCOUNT) {
        match entry.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => {}
            Err(e) => {
                log::warn!("OS keyring 删除失败（继续清理文件 fallback）: {e}");
            }
        }
    }
    let home = paths::minicoding_home().context("定位 MINICODING_HOME 失败")?;
    ensure_not_symlink(home.as_std_path())?;
    let path = home.join("credentials");
    ensure_not_symlink(path.as_std_path())?;
    if path.exists() {
        std::fs::remove_file(path.as_std_path())
            .with_context(|| format!("删除 credentials 文件失败: {path}"))?;
    }
    Ok(())
}

/// 返回配置文件路径（供前端"打开配置文件"功能用）。
///
/// # Errors
/// 无法确定 minicoding home 目录时返回错误。
pub fn config_file_path() -> Result<camino::Utf8PathBuf> {
    paths::config_path().context("无法确定配置文件路径")
}

/// 读取上下文配置（`[context]` 段：turn 超时 / 压缩开关）。
///
/// 配置文件不存在时返回默认值（`ContextConfig::default()`，turn 超时 600s、
/// 压缩开启）。
///
/// # Errors
/// 配置文件存在但解析失败且无 last-known-good 回退时返回错误。
pub fn get_context_config() -> Result<minicoding_core::config::ContextConfig> {
    let config = load_config().map_err(|e| anyhow::anyhow!("加载配置失败: {e}"))?;
    Ok(config.context)
}

/// 保存上下文配置（`[context]` 段）到 `~/.minicoding/config.toml`。
///
/// 读取现有完整配置（保留 `provider`/`tools`/`hooks` 等其他段），替换 `[context]` 段，
/// 原子写入（tmp + rename）。sidecar 启动时 `minicoding serve` 会读取本段生效。
///
/// 与 `save_provider_config` 对齐的 `expected_revision` 乐观并发防陈旧写：
/// 不匹配时返回 `StaleWrite` 错误不覆盖，成功后 `revision` 原子自增；`None` 表示无条件写入。
///
/// # Errors
/// 配置文件序列化失败、IO 错误、revision 不匹配时返回错误。
pub fn save_context_config(
    context: minicoding_core::config::ContextConfig,
    expected_revision: Option<u64>,
) -> Result<()> {
    let _write_guard = CONFIG_WRITE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let config_path = paths::config_path().context("无法确定配置文件路径")?;
    if let Some(parent) = config_path.parent()
        && !parent.as_str().is_empty()
    {
        ensure_not_symlink(parent.as_std_path())?;
    }
    ensure_not_symlink(config_path.as_std_path())?;
    let mut config = if config_path.exists() {
        load_config().map_err(|e| anyhow::anyhow!("加载配置失败（拒绝覆盖损坏文件）: {e}"))?
    } else {
        minicoding_core::config::RuntimeConfig::default()
    };
    if let Some(expected) = expected_revision
        && config.revision != expected
    {
        return Err(anyhow::anyhow!(
            "StaleWrite: 配置修订号不匹配（当前 {}，期望 {}），请刷新后重试",
            config.revision,
            expected
        ));
    }
    config.revision = config.revision.saturating_add(1);
    config.context = context;

    if let Some(parent) = config_path.parent()
        && !parent.as_str().is_empty()
    {
        paths::ensure_private_dir(parent).with_context(|| format!("创建配置目录失败: {parent}"))?;
    }
    let serialized = toml::to_string_pretty(&config).context("序列化配置失败")?;
    // 原子写入（0600 权限 + 唯一临时文件名 + 失败清理，与 save_provider_config 一致）
    let tmp = unique_tmp_path(&config_path);
    let write_res = write_private(tmp.as_std_path(), serialized.as_bytes())
        .with_context(|| format!("写入配置临时文件失败: {tmp}"))
        .and_then(|()| {
            std::fs::rename(&tmp, &config_path)
                .with_context(|| format!("rename 配置文件失败: {tmp} -> {config_path}"))
        });
    if write_res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    write_res?;
    log::info!("context 配置已保存: {config_path}");
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    #![allow(unsafe_code)] // Rust 2024: set_var/remove_var 标记 unsafe
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// `save_provider_config` + `get_provider_config` 往返测试（隔离 MINICODING_HOME）。
    #[test]
    fn provider_config_round_trip() {
        let _guard = ENV_LOCK.lock().expect("env lock poisoned");
        let tmp = tempfile::tempdir().expect("create tempdir");
        // SAFETY: 持有 ENV_LOCK 保证串行，无并发 set_var 风险。
        unsafe {
            std::env::set_var("MINICODING_HOME", tmp.path());
        }

        let provider = ProviderConfig {
            default: "openai".into(),
            name: Some("deepseek".into()),
            api_base: "https://api.deepseek.com/v1".into(),
            api_key: String::new(), // 不落明文
            model: "deepseek-chat".into(),
            timeout_sec: 60,
            max_retries: 3,
            small: None,
            fallbacks: Vec::new(),
            roles: std::collections::HashMap::new(),
            supports_vision: None,
        };

        save_provider_config(provider.clone(), None).expect("save provider config");

        let loaded = get_provider_config().expect("get provider config");
        assert_eq!(loaded.default, "openai");
        assert_eq!(loaded.name.as_deref(), Some("deepseek"));
        assert_eq!(loaded.api_base, "https://api.deepseek.com/v1");
        assert_eq!(loaded.model, "deepseek-chat");
        assert!(loaded.api_key.is_empty(), "api_key 不应落明文");

        // `env:VAR` 引用必须保留，而明文密钥（含 fallbacks/small/roles）必须剥离
        let mut with_refs = provider;
        with_refs.api_key = "env:DEEPSEEK_API_KEY".into();
        with_refs.small = Some(minicoding_core::config::SmallProviderConfig {
            model: "deepseek-chat".into(),
            api_base: None,
            api_key: Some("sk-plaintext-leak".into()),
        });
        save_provider_config(with_refs, None).expect("save env ref");
        let reloaded = get_provider_config().expect("reload env ref");
        assert_eq!(reloaded.api_key, "env:DEEPSEEK_API_KEY");
        assert!(
            reloaded
                .small
                .as_ref()
                .and_then(|s| s.api_key.as_ref())
                .is_none(),
            "small 明文密钥应被剥离"
        );

        // SAFETY: 同上。
        unsafe {
            std::env::remove_var("MINICODING_HOME");
        }
    }

    /// revision 自增 + 陈旧写被拒。
    #[test]
    fn stale_write_rejected_and_revision_increments() {
        let _guard = ENV_LOCK.lock().expect("env lock poisoned");
        let tmp = tempfile::tempdir().expect("create tempdir");
        // SAFETY: 持有 ENV_LOCK 保证串行，无并发 set_var 风险。
        unsafe {
            std::env::set_var("MINICODING_HOME", tmp.path());
        }

        let provider = ProviderConfig {
            default: "openai".into(),
            name: None,
            api_base: "https://api.openai.com/v1".into(),
            api_key: String::new(),
            model: "gpt-4".into(),
            timeout_sec: 60,
            max_retries: 3,
            small: None,
            fallbacks: Vec::new(),
            roles: std::collections::HashMap::new(),
            supports_vision: None,
        };
        // 首次保存 revision 0 → 1
        save_provider_config(provider.clone(), Some(0)).expect("首写应成功");
        assert_eq!(
            load_config().expect("load").revision,
            1,
            "保存后 revision 应自增"
        );

        // 用陈旧 revision 0 再写 → StaleWrite 拒绝
        let err = save_provider_config(provider.clone(), Some(0)).expect_err("陈旧写应被拒");
        assert!(
            err.to_string().contains("StaleWrite"),
            "错误应标记 StaleWrite: {err}"
        );
        assert_eq!(
            load_config().expect("load").revision,
            1,
            "拒绝后 revision 不变"
        );

        // 用当前 revision 1 写 → 成功，自增到 2
        save_provider_config(provider, Some(1)).expect("当前 revision 写应成功");
        assert_eq!(load_config().expect("load").revision, 2);

        // SAFETY: 同上。
        unsafe {
            std::env::remove_var("MINICODING_HOME");
        }
    }

    /// context 段保存同样受 revision 防陈旧（与 provider 段一致）。
    #[test]
    fn stale_write_rejected_and_revision_increments_context() {
        let _guard = ENV_LOCK.lock().expect("env lock poisoned");
        let tmp = tempfile::tempdir().expect("create tempdir");
        // SAFETY: 持有 ENV_LOCK 保证串行，无并发 set_var 风险。
        unsafe {
            std::env::set_var("MINICODING_HOME", tmp.path());
        }

        let context = minicoding_core::config::ContextConfig::default();
        // 首次保存 revision 0 → 1
        save_context_config(context.clone(), Some(0)).expect("首写应成功");
        assert_eq!(load_config().expect("load").revision, 1);

        // 陈旧 revision 0 再写 → StaleWrite 拒绝
        let err = save_context_config(context.clone(), Some(0)).expect_err("陈旧写应被拒");
        assert!(
            err.to_string().contains("StaleWrite"),
            "错误应标记 StaleWrite: {err}"
        );
        assert_eq!(
            load_config().expect("load").revision,
            1,
            "拒绝后 revision 不变"
        );

        // 当前 revision 1 写 → 成功，自增到 2
        save_context_config(context, Some(1)).expect("当前 revision 写应成功");
        assert_eq!(load_config().expect("load").revision, 2);

        // SAFETY: 同上。
        unsafe {
            std::env::remove_var("MINICODING_HOME");
        }
    }

    /// `get_provider_config` 在无配置文件时返回默认值。
    #[test]
    fn get_provider_config_defaults_when_no_file() {
        let _guard = ENV_LOCK.lock().expect("env lock poisoned");
        let tmp = tempfile::tempdir().expect("create tempdir");
        // SAFETY: 持有 ENV_LOCK 保证串行。
        unsafe {
            std::env::set_var("MINICODING_HOME", tmp.path());
        }

        let loaded = get_provider_config().expect("get provider config");
        assert_eq!(loaded.default, "openai");
        assert_eq!(loaded.api_base, "https://api.openai.com/v1");

        // SAFETY: 同上。
        unsafe {
            std::env::remove_var("MINICODING_HOME");
        }
    }

    #[test]
    fn sanitize_config_api_key_preserves_env_ref_and_clears_plaintext() {
        let mut env_ref = " env:OPENAI_API_KEY ".to_string();
        sanitize_config_api_key(&mut env_ref);
        assert_eq!(env_ref, "env:OPENAI_API_KEY");

        let mut plaintext = "sk-live-secret-123456".to_string();
        sanitize_config_api_key(&mut plaintext);
        assert!(plaintext.is_empty());

        let mut opt_plain = Some("sk-fallback-secret".to_string());
        sanitize_optional_config_api_key(&mut opt_plain);
        assert!(opt_plain.is_none());

        let mut opt_env = Some("env:DEEPSEEK_API_KEY".to_string());
        sanitize_optional_config_api_key(&mut opt_env);
        assert_eq!(opt_env.as_deref(), Some("env:DEEPSEEK_API_KEY"));
    }
}
