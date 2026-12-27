//! 凭证存储：OS keyring + 文件 fallback（C-04）。
//!
//! API key 优先级（高 → 低）：
//! 1. CLI `--api-key` 参数（由 `builder` 直接传入，不经本模块）；
//! 2. `OPENAI_API_KEY` 环境变量（由 `builder` 读取，不经本模块）；
//! 3. OS keyring（本模块 `load_api_key`）；
//! 4. 文件 fallback `~/.minicoding/credentials`（0600 权限）。
//!
//! ## keyring 不可用时降级
//!
//! Linux 无 D-Bus / 无 secret-service 守护时 `keyring` crate 返回错误，本模块
//! 自动降级到文件 fallback（0600 权限），不阻塞启动。降级事件记 warn 日志。
//!
//! ## 凭证不出现在配置明文
//!
//! `config.toml` 中 `[provider] api_key` 字段仅支持 `env:VAR` 语法或留空；
//! 真实凭证由本模块管理，不落 `config.toml` 明文（C-04）。
//!
//! 详见 `docs/security.md` §6、`docs/rules.md` C-04。

use anyhow::{Context, Result};
// 实现迁 sdk，测试仍引用文件 helper
pub use crate::sdk::cred::load_api_key_from_file;
use camino::Utf8PathBuf;
use minicoding_core::paths;
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(feature = "cred-keyring")]
use minicoding_core::util::{KEYRING_ACCOUNT, KEYRING_SERVICE};

static CRED_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 文件 fallback 路径：`~/.minicoding/credentials`（0600 权限）。
fn credentials_file_path() -> Result<Utf8PathBuf> {
    Ok(paths::minicoding_home()?.join("credentials"))
}

/// 从 keyring 或文件 fallback 加载 API key。
///
/// 优先尝试 OS keyring；失败时降级到 `~/.minicoding/credentials` 文件。
/// 两者均不可用且无 env 兜底时返回 `None`，由调用方决定是否报错。
///
/// # Errors
/// 仅在文件 fallback 存在但读取失败（IO 错误、权限错误）时返回错误；
/// keyring 不可用或文件不存在均返回 `Ok(None)`。
pub fn load_api_key() -> Result<Option<String>> {
    crate::sdk::cred::load_api_key()
}

/// 把 API key 写入 keyring（失败时降级到文件 fallback）。
///
/// # Errors
/// keyring 写入失败且文件 fallback 写入失败时返回错误。
pub fn store_api_key(key: &str) -> Result<()> {
    // 1. 尝试 OS keyring；成功后清理历史明文 fallback 文件，避免旧密钥残留磁盘（C-04）。
    match try_keyring_set(key) {
        Ok(()) => {
            if let Ok(path) = credentials_file_path()
                && let Ok(meta) = fs::symlink_metadata(path.as_std_path())
                && !meta.file_type().is_symlink()
                && meta.is_file()
            {
                let _ = fs::remove_file(path.as_std_path());
            }
            tracing::info!("api key 已写入 OS keyring");
            return Ok(());
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                "OS keyring 写入失败，降级到文件 fallback（C-04）"
            );
        }
    }

    // 2. 文件 fallback
    store_api_key_to_file(key)
}

/// 仅写入文件 fallback（不查 keyring，测试用）：以 `0600` 原子创建唯一临时文件再 rename，
/// 消除先 `0644` 写入后 `chmod` 的权限暴露窗口与固定 `.tmp` 竞态（C-04）。
///
/// # Errors
/// 文件 IO 或符号链接拒止失败时返回错误。
fn store_api_key_to_file(key: &str) -> Result<()> {
    let path = credentials_file_path()?;
    if let Ok(meta) = fs::symlink_metadata(path.as_std_path())
        && meta.file_type().is_symlink()
    {
        anyhow::bail!("refusing to write credentials through symlink: {path}");
    }
    if let Some(parent) = path.parent() {
        paths::ensure_private_dir(parent)
            .with_context(|| format!("创建 credentials 父目录失败: {parent}"))?;
    }
    let seq = CRED_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = Utf8PathBuf::from(format!(
        "{}.{}.{seq}.tmp",
        path.as_str(),
        std::process::id()
    ));
    let res = minicoding_core::util::write_private(tmp.as_std_path(), key.as_bytes())
        .with_context(|| format!("写入 credentials 临时文件失败: {tmp}"))
        .and_then(|()| {
            fs::rename(tmp.as_std_path(), path.as_std_path())
                .with_context(|| format!("rename credentials 失败: {tmp} -> {path}"))
        });
    if res.is_err() {
        let _ = fs::remove_file(tmp.as_std_path());
    }
    res?;
    tracing::info!("api key 已写入文件 fallback（0600）");
    Ok(())
}

/// 写入 OS keyring。
#[cfg(feature = "cred-keyring")]
fn try_keyring_set(key: &str) -> Result<()> {
    let entry =
        keyring::Entry::new(KEYRING_SERVICE, KEYRING_ACCOUNT).context("创建 keyring entry 失败")?;
    entry
        .set_password(key)
        .map_err(|e| anyhow::anyhow!("keyring set 失败: {e}"))
}

#[cfg(not(feature = "cred-keyring"))]
fn try_keyring_set(_key: &str) -> Result<()> {
    anyhow::bail!("cred-keyring feature disabled")
}

/// 删除 keyring 中的 API key（`minicoding cred delete` 用）。
///
/// # Errors
/// keyring 删除失败时返回错误（文件 fallback 不存在删除概念，best-effort 删除文件）。
pub fn delete_api_key() -> Result<()> {
    #[cfg(feature = "cred-keyring")]
    {
        let entry = keyring::Entry::new(KEYRING_SERVICE, KEYRING_ACCOUNT)
            .context("创建 keyring entry 失败")?;
        match entry.delete_credential() {
            Ok(()) => {
                tracing::info!("keyring 凭证已删除");
            }
            Err(keyring::Error::NoEntry) => {
                tracing::debug!("keyring 中无凭证，跳过删除");
            }
            Err(e) => {
                return Err(anyhow::anyhow!("keyring delete 失败: {e}"));
            }
        }
    }
    // best-effort 删除文件 fallback
    let path = credentials_file_path()?;
    if path.exists() {
        let _ = fs::remove_file(&path);
        tracing::info!("文件 fallback 凭证已删除");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use crate::test_env::{ENV_LOCK, EnvGuard};

    /// 文件 fallback 写入 + 读取 + 删除的集成测试。
    ///
    /// 使用临时 `MINICODING_HOME` 隔离，避免污染真实用户目录。
    /// keyring 部分依赖 OS 守护进程，CI 可能不可用，故仅测文件 fallback。
    #[test]
    fn file_fallback_round_trip() {
        let _lock = ENV_LOCK.blocking_lock();
        let tmp = tempfile::tempdir().expect("create tempdir");
        let _env = EnvGuard::set(tmp.path().to_str().expect("utf8 path"));

        // 写入（绕过 keyring，仅测文件 fallback）
        store_api_key_to_file("sk-test-key-12345").expect("store api key to file");

        // 读取
        let loaded = load_api_key_from_file().expect("load api key from file");
        assert_eq!(loaded.as_deref(), Some("sk-test-key-12345"));

        // 删除
        delete_api_key().expect("delete api key");
        let after = load_api_key_from_file().expect("load after delete");
        assert!(after.is_none(), "credentials should be deleted");
    }

    /// 空内容应被视为无凭证。
    #[test]
    fn empty_file_returns_none() {
        let _lock = ENV_LOCK.blocking_lock();
        let tmp = tempfile::tempdir().expect("create tempdir");
        let _env = EnvGuard::set(tmp.path().to_str().expect("utf8 path"));

        let path = credentials_file_path().unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "   \n\n").unwrap();

        let loaded = load_api_key_from_file().expect("load api key from file");
        assert!(loaded.is_none(), "空文件应返回 None");
    }

    /// 不存在文件应返回 None（不报错）。
    #[test]
    fn missing_file_returns_none() {
        let _lock = ENV_LOCK.blocking_lock();
        let tmp = tempfile::tempdir().expect("create tempdir");
        let _env = EnvGuard::set(tmp.path().to_str().expect("utf8 path"));

        let loaded = load_api_key_from_file().expect("load api key from file");
        assert!(loaded.is_none(), "不存在的文件应返回 None");
    }

    /// 文件 fallback 权限应为 0600（仅 Linux/Unix 校验）。
    #[cfg(unix)]
    #[test]
    fn file_permissions_are_0600() {
        let _lock = ENV_LOCK.blocking_lock();
        let tmp = tempfile::tempdir().expect("create tempdir");
        let _env = EnvGuard::set(tmp.path().to_str().expect("utf8 path"));

        store_api_key_to_file("sk-test-perms").expect("store api key to file");

        let path = credentials_file_path().unwrap();
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::metadata(&path).expect("metadata");
        let mode = meta.permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "credentials 文件权限应为 0600");
    }
}
