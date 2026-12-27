//! 凭证重解析器：每次请求重解析凭证，缓存 ≤TTL，换 key 零重启。
//!
//! 设计目标（`design.md` §7、`security.md` §2.5）：
//! - provider 不再持有 `api_key: String`（构造期一次性快照），改经 `resolve` 每次
//!   请求读取——keyring/env 中凭证变更后 ≤TTL 内新请求自动生效；
//! - TTL 缓存避免每次请求都打 keyring（keyring 是进程外服务，高频读有性能/稳定性
//!   代价）；`invalidate` 供"保存配置后"立即清缓存（零等待生效）；
//! - C-04 不放松：凭证仅存内存缓存与 OS keyring/env，不落盘明文，不做日志。
//!
//! 语义：`resolve` 命中未过期缓存直接返回；过期后调用注入的 `loader` 重读，
//! loader 返回 `None`（如 CLI 一次性 `--api-key`，keyring/env 无来源）时**保留旧
//! 缓存继续用**——避免构造期 seed 的凭证在 TTL 后失效，导致进程内 key 无法再用。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use minicoding_core::model::LlmError;

/// 单条缓存的凭证。
#[derive(Debug, Clone)]
struct CachedCred {
    key: String,
    fetched_at: Instant,
}

/// 凭证重读回调：`provider` 名 → 凭证（`None` 表示无来源，如 CLI 一次性 key）。
pub type CredentialLoader = Arc<dyn Fn(&str) -> Result<Option<String>, LlmError> + Send + Sync>;

/// 凭证重解析器（线程安全，可 `Arc` 共享）。
///
/// `loader` 决定重读来源（keyring/env/配置），由调用方（CLI/server/desktop）注入；
/// 默认（`CredentialResolver::from_env`）从 `{PROVIDER}_API_KEY` 环境变量读取。
pub struct CredentialResolver {
    cache: Mutex<HashMap<String, CachedCred>>,
    /// 串行化 TTL 过期后的后端重读（singleflight 防惊群：并发请求仅触发一次 OS keyring / env 查询）。
    /// 锁序严格保持 `refresh_lock -> cache`，杜绝死锁。
    refresh_lock: Mutex<()>,
    ttl: Duration,
    loader: CredentialLoader,
}

impl std::fmt::Debug for CredentialResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialResolver")
            .field("ttl", &self.ttl)
            .finish_non_exhaustive()
    }
}

impl CredentialResolver {
    /// 构造解析器（默认 TTL 60s）。
    pub fn new(ttl: Duration, loader: CredentialLoader) -> Self {
        Self {
            cache: Mutex::new(HashMap::new()),
            refresh_lock: Mutex::new(()),
            ttl,
            loader,
        }
    }

    /// 从环境变量构造解析器：`loader` 读 `{PROVIDER}_API_KEY`（大写，`-`→`_`）。
    #[must_use]
    pub fn from_env() -> Self {
        Self::new(
            DEFAULT_TTL,
            Arc::new(|provider: &str| {
                let var = format!("{}_API_KEY", provider.to_uppercase().replace('-', "_"));
                Ok(std::env::var(&var).ok())
            }),
        )
    }

    /// Construct a static-key resolver that never falls back to environment variables.
    ///
    /// Used when an explicit key is passed for a provider/endpoint so TTL expiry
    /// cannot accidentally substitute an unrelated `OPENAI_API_KEY` from the host environment.
    #[must_use]
    pub fn static_key(provider: &str, key: String) -> Self {
        let resolver = Self::new(DEFAULT_TTL, Arc::new(|_| Ok(None)));
        resolver.seed(provider, key);
        resolver
    }

    /// 构造期预填充缓存（已知 key 直接生效，如 CLI `--api-key`/server keyring 读取）。
    ///
    /// # Panics
    /// 内部缓存锁被污染时 panic（构造期单线程使用，正常不会发生）。
    pub fn seed(&self, provider: &str, key: String) {
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                provider.to_string(),
                CachedCred {
                    key,
                    fetched_at: Instant::now(),
                },
            );
    }

    /// 解析凭证：缓存命中且未过期直接返回；否则 `loader` 重读。
    ///
    /// `loader` 返回 `None` 且缓存有旧值时保留旧值，缓存与 loader 均无值时返回 `Ok(None)`。
    ///
    /// # Errors
    /// `loader` 读取失败（keyring 不可用等）时返回 `LlmError`。
    pub fn resolve(&self, provider: &str) -> Result<Option<String>, LlmError> {
        {
            let cache = self
                .cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(c) = cache
                .get(provider)
                .filter(|c| c.fetched_at.elapsed() <= self.ttl)
            {
                return Ok(Some(c.key.clone()));
            }
        }
        // Singleflight 刷源锁 + 二次检查缓存：防止并发子代理或并行请求在 TTL 到期瞬间同时击穿 OS keyring。
        let _refresh_guard = self
            .refresh_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        {
            let cache = self
                .cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(c) = cache
                .get(provider)
                .filter(|c| c.fetched_at.elapsed() <= self.ttl)
            {
                return Ok(Some(c.key.clone()));
            }
        }
        let fresh = (self.loader)(provider)?;
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(key) = fresh {
            cache.insert(
                provider.to_string(),
                CachedCred {
                    key: key.clone(),
                    fetched_at: Instant::now(),
                },
            );
            Ok(Some(key))
        } else if let Some(c) = cache.get_mut(provider) {
            // 刷新 TTL 时间戳，避免 static_key 或返回 None 的 keyring loader 在首个 TTL 过期后每请求重复查源。
            c.fetched_at = Instant::now();
            Ok(Some(c.key.clone()))
        } else {
            Ok(None)
        }
    }

    /// 失效某 provider 的缓存（保存配置/换 key 后调用，下次 `resolve` 立即重读）。
    pub fn invalidate(&self, provider: &str) {
        self.cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(provider);
    }
}

/// 默认 TTL（60s）：折中"换 key 生效延迟"与"keyring 读取频率"。
pub const DEFAULT_TTL: Duration = Duration::from_secs(60);

#[cfg(test)]
mod tests {
    use super::*;

    fn env_loader() -> CredentialLoader {
        Arc::new(|p: &str| Ok(Some(format!("env-{p}"))))
    }

    #[test]
    fn resolve_hits_cache_within_ttl() {
        let r = CredentialResolver::new(Duration::from_secs(60), env_loader());
        r.seed("openai", "seed-key".into());
        assert_eq!(r.resolve("openai").unwrap().as_deref(), Some("seed-key"));
        // TTL 内 loader 不被调用（loader 返回 env-key，seed 优先命中）
    }

    #[test]
    fn resolve_after_ttl_reruns_loader() {
        let r = CredentialResolver::new(Duration::from_secs(0), env_loader());
        r.seed("openai", "seed-key".into());
        // TTL=0：立即过期 → loader 重读
        assert_eq!(r.resolve("openai").unwrap().as_deref(), Some("env-openai"));
    }

    #[test]
    fn invalidate_forces_reresolve() {
        let r = CredentialResolver::new(Duration::from_secs(60), env_loader());
        r.seed("openai", "seed-key".into());
        r.invalidate("openai");
        assert_eq!(r.resolve("openai").unwrap().as_deref(), Some("env-openai"));
    }

    #[test]
    fn loader_none_keeps_stale_cache() {
        let loader: CredentialLoader = Arc::new(|_| Ok(None));
        let r = CredentialResolver::new(Duration::from_secs(0), loader);
        r.seed("openai", "seed-key".into());
        assert_eq!(r.resolve("openai").unwrap().as_deref(), Some("seed-key"));
    }

    #[test]
    fn static_key_never_falls_back_to_env() {
        let r = CredentialResolver::static_key("openai", "custom-endpoint-key".into());
        assert_eq!(
            r.resolve("openai").unwrap().as_deref(),
            Some("custom-endpoint-key")
        );
    }

    #[test]
    fn loader_none_refreshes_ttl_to_avoid_per_request_hammering() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let loader: CredentialLoader = Arc::new(move |_| {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        });
        let r = CredentialResolver::new(Duration::from_secs(60), loader);
        r.seed("openai", "seed-key".into());
        // 强制老化初始时间戳模拟 TTL 过期
        if let Some(c) = r.cache.lock().unwrap().get_mut("openai")
            && let Some(old) = Instant::now().checked_sub(Duration::from_secs(120))
        {
            c.fetched_at = old;
        }
        assert_eq!(r.resolve("openai").unwrap().as_deref(), Some("seed-key"));
        assert_eq!(r.resolve("openai").unwrap().as_deref(), Some("seed-key"));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "loader 返回 None 保留旧缓存时应刷新 fetched_at，避免后续每次请求重复触发 loader"
        );
    }

    #[test]
    fn concurrent_expired_resolves_coalesce_to_single_loader_call() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let loader: CredentialLoader = Arc::new(move |_| {
            calls_ref.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(25));
            Ok(Some("refreshed-key".to_string()))
        });
        let resolver = Arc::new(CredentialResolver::new(Duration::from_secs(60), loader));
        let barrier = Arc::new(std::sync::Barrier::new(4));
        let mut handles = Vec::new();
        for _ in 0..4 {
            let r = Arc::clone(&resolver);
            let b = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                b.wait();
                r.resolve("openai").expect("resolve")
            }));
        }
        for h in handles {
            assert_eq!(h.join().unwrap().as_deref(), Some("refreshed-key"));
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "concurrent misses must coalesce via refresh_lock so loader runs only once"
        );
    }
}
