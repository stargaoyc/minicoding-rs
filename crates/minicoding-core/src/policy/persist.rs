//! 用户级权限决策持久化。
//!
//! `AllowAlways`/`DenyAlways` 落盘到 `~/.minicoding/policy.toml`：
//!
//! ```toml
//! [allow]
//! "fs.write" = true
//! "fs.write@src/generated" = true
//!
//! [deny]
//! "shell.run" = "user declined network commands"
//! "fs.write@src/generated/internal" = "no internal writes"
//! ```
//!
//! 语义与边界：
//! - **两级粒度**：键为 `"tool"`（工具级）或 `"tool@相对路径前缀"`（路径级，
//!   specificity 更高）。查询取**最长命中前缀**；同长度跨表冲突时 **deny 胜**
//!   （fail-closed）；无路径命中时回退工具级，仍 deny 优先。
//! - **C-23 安全**：项目约束文件（AGENTS.md 等）的询问不提供 Always 选项，
//!   且消费方仅在 prompt 选项含 Always 时查表——受保护文件不会被持久化规则
//!   静默放行。
//! - **0600**：unix 下落盘后收紧权限（与 `mcp_choices.toml` 同标准，C-04）。

use camino::Utf8PathBuf;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// policy.toml 持久化错误（由裸 `String` 收敛为具体类型，
/// AGENTS §2.3 thiserror 约定）。
#[derive(Debug, thiserror::Error)]
pub enum PolicyPersistError {
    /// 既有文件解析失败。
    #[error("policy.toml 解析失败: {0}")]
    Parse(String),
    /// 序列化失败。
    #[error("policy.toml 序列化失败: {0}")]
    Serialize(String),
    /// 文件 IO 失败（创建目录/写 tmp/rename）。
    #[error("policy.toml 写入失败: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone)]
struct CachedPolicyFile {
    mtime: Option<std::time::SystemTime>,
    len: u64,
    file: std::sync::Arc<PolicyFile>,
}

/// 持久化策略存储（tool / `tool@path-prefix` → 决策）。
///
/// 支持 workdir 作用域与 `(mtime, len)` 内存缓存，避免高频工具调用重复读取与解析 TOML。
#[derive(Debug, Clone)]
pub struct PolicyPersist {
    path: Utf8PathBuf,
    workdir: std::sync::Arc<std::sync::RwLock<Option<Utf8PathBuf>>>,
    cache: std::sync::Arc<std::sync::RwLock<Option<CachedPolicyFile>>>,
}

/// policy.toml 磁盘结构。
#[derive(Debug, Default, Serialize, Deserialize)]
struct PolicyFile {
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    allow: BTreeMap<String, bool>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    deny: BTreeMap<String, String>,
    /// 规则创建时间（键 → RFC3339）。超过 [`POLICY_TTL`] 的规则查询时
    /// 视为过期（惰性：不主动清理，命中时忽略）。
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    created_at: BTreeMap<String, String>,
}

/// 权限规则 TTL（30 天）。超过后自动失效，需重新确认。
const POLICY_TTL: time::Duration = time::Duration::days(30);
/// `policy.toml` 最大读取字节数（512 KiB，防异常大文件 OOM）。
const MAX_POLICY_FILE_BYTES: u64 = 512 * 1024;
/// 进程内串行化 `policy.toml` 读-改-写互斥锁（防多并发会话互相覆盖 `AllowAlways`/`DenyAlways`）。
static POLICY_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

impl PolicyPersist {
    /// 创建指向 `path` 的存储（调用方经 [`crate::paths::policy_path`] 构造）。
    #[must_use]
    pub fn new(path: Utf8PathBuf) -> Self {
        Self {
            path,
            workdir: std::sync::Arc::new(std::sync::RwLock::new(None)),
            cache: std::sync::Arc::new(std::sync::RwLock::new(None)),
        }
    }

    /// 创建带 workdir 作用域的存储（跨项目同名路径不互通）。
    #[must_use]
    pub fn with_workdir(path: Utf8PathBuf, workdir: Utf8PathBuf) -> Self {
        let workdir = std::fs::canonicalize(workdir.as_std_path())
            .ok()
            .and_then(|p| Utf8PathBuf::from_path_buf(p).ok())
            .unwrap_or(workdir);
        Self {
            path,
            workdir: std::sync::Arc::new(std::sync::RwLock::new(Some(workdir))),
            cache: std::sync::Arc::new(std::sync::RwLock::new(None)),
        }
    }

    /// 读取并按 `(mtime, len)` 缓存 `policy.toml`，文件未变化时直接命中内存副本；
    /// 文件删除、变为符号链接或超限时同步清空缓存避免残留过期副本。
    fn load_cached_file(&self) -> Option<std::sync::Arc<PolicyFile>> {
        let clear_cache = || {
            *self
                .cache
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        };
        let Ok(meta) = std::fs::symlink_metadata(self.path.as_std_path()) else {
            clear_cache();
            return None;
        };
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_POLICY_FILE_BYTES {
            clear_cache();
            return None;
        }
        let mtime = meta.modified().ok();
        let len = meta.len();
        if let Some(hit) = self
            .cache
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .filter(|c| c.len == len && c.mtime == mtime && mtime.is_some())
        {
            return Some(std::sync::Arc::clone(&hit.file));
        }
        let Ok(text) = crate::util::read_file_strict_bounded_utf8(
            self.path.as_std_path(),
            usize::try_from(MAX_POLICY_FILE_BYTES).unwrap_or(512 * 1024),
        ) else {
            clear_cache();
            return None;
        };
        let Ok(parsed_raw) = toml::from_str::<PolicyFile>(&text) else {
            clear_cache();
            return None;
        };
        let parsed = std::sync::Arc::new(parsed_raw);
        *self
            .cache
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(CachedPolicyFile {
            mtime,
            len,
            file: std::sync::Arc::clone(&parsed),
        });
        Some(parsed)
    }

    /// 更新当前权限作用域工作目录（供 `Runtime::switch_workdir` 同步锚点）。
    pub fn set_workdir(&self, workdir: Utf8PathBuf) {
        let canonical = std::fs::canonicalize(workdir.as_std_path())
            .ok()
            .and_then(|p| Utf8PathBuf::from_path_buf(p).ok())
            .unwrap_or(workdir);
        *self
            .workdir
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(canonical);
    }

    /// 当前 workdir 作用域前缀（`"<workdir>:"`）；无 workdir 时为空串。
    fn scope_prefix(&self) -> String {
        self.workdir
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map_or_else(String::new, |wd| format!("{wd}:"))
    }

    /// 构造查询/写入键：`{scope}{tool}` 或 `{scope}{tool}@{prefix}`。
    fn key(&self, tool: &str, prefix: Option<&str>) -> String {
        match prefix {
            Some(p) => format!("{}{tool}@{p}", self.scope_prefix()),
            None => format!("{}{tool}", self.scope_prefix()),
        }
    }

    /// 剥离当前 workdir 作用域前缀，兼容 Windows 盘符冒号（如 `C:\proj:fs.write@src`）。
    ///
    /// 返回 `Some(body)` 表示命中当前作用域或旧式无作用域全局键；否则返回 `None`。
    fn strip_scope_prefix<'a>(&self, key: &'a str) -> Option<&'a str> {
        let scope = self.scope_prefix();
        if !scope.is_empty()
            && let Some(rest) = key.strip_prefix(&scope)
        {
            return Some(rest);
        }
        if !key.contains(':') {
            return Some(key);
        }
        None
    }

    /// 规则是否过期（`created_at` 缺失视为不过期——历史数据兼容）。
    fn expired(file: &PolicyFile, key: &str) -> bool {
        let Some(created) = file.created_at.get(key) else {
            return false;
        };
        let Ok(ts) =
            time::OffsetDateTime::parse(created, &time::format_description::well_known::Rfc3339)
        else {
            return false;
        };
        time::OffsetDateTime::now_utc() - ts > POLICY_TTL
    }

    /// 工具级查询：`Some(true)`=allow，`Some(false)`=deny，`None`=无记录。
    ///
    /// 文件不存在/解析失败一律视为无记录（fail-open 回正常询问链，持久化层
    /// 故障不阻塞会话）。
    #[must_use]
    pub fn decision_for(&self, tool: &str) -> Option<bool> {
        self.decision_for_path(tool, None)
    }

    /// 路径感知查询（升级）：`path` 为工作目录内相对路径。
    ///
    /// specificity 从高到低：
    /// 1. `deny[tool@prefix]` / `allow[tool@prefix]` 中**最长命中前缀**者；
    ///    同长度跨表冲突时 deny 胜；
    /// 2. 无路径命中时回退工具级：`deny[tool]` 优先于 `allow[tool]`
    ///    （fail-closed）；均无则 `None`。
    #[must_use]
    pub fn decision_for_path(&self, tool: &str, path: Option<&str>) -> Option<bool> {
        // 路径级：分别取 deny/allow 最长命中前缀长度。
        // 键形如 `tool@prefix`（旧式全局）或 `<workdir>:tool@prefix`（作用域）；
        // 仅匹配属于当前 workdir 的键 + 旧式无 `:` 全局键；TTL 过期键跳过。
        // `longest` 定义为关联函数外提（items_after_statements 约束），
        // 闭包参数在调用处绑定。
        fn longest<'a>(
            keys: impl Iterator<Item = &'a String> + Clone,
            tool_prefix: &str,
            p: &'a str,
            policy: &PolicyPersist,
            file: &PolicyFile,
        ) -> Option<usize> {
            let norm_p = crate::util::normalize_lexical_rel_path(&p.replace('\\', "/"));
            keys.filter(|k| !PolicyPersist::expired(file, k))
                .filter_map(|k| {
                    policy
                        .strip_scope_prefix(k.as_str())?
                        .strip_prefix(tool_prefix)
                })
                .filter_map(|prefix| {
                    let norm_pref = crate::util::normalize_lexical_rel_path(
                        prefix.replace('\\', "/").trim_end_matches('/'),
                    );
                    let matched = {
                        #[cfg(windows)]
                        {
                            let p_low = norm_p.to_ascii_lowercase();
                            let pref_low = norm_pref.to_ascii_lowercase();
                            p_low.starts_with(&pref_low)
                                && (pref_low.is_empty()
                                    || p_low.len() == pref_low.len()
                                    || p_low[pref_low.len()..].starts_with('/'))
                        }
                        #[cfg(not(windows))]
                        {
                            norm_p.starts_with(&norm_pref)
                                && (norm_pref.is_empty()
                                    || norm_p.len() == norm_pref.len()
                                    || norm_p[norm_pref.len()..].starts_with('/'))
                        }
                    };
                    // 按归一化后的前缀长度比较特指度，防止 `./src/` (6) 压过更具体的 `src/a` (5)。
                    matched.then_some(norm_pref.len())
                })
                .max()
        }

        let file = self.load_cached_file()?;

        if let Some(p) = path {
            let tool_prefix = format!("{tool}@");
            let deny_hit = longest(file.deny.keys(), &tool_prefix, p, self, &file);
            let allow_hit = longest(file.allow.keys(), &tool_prefix, p, self, &file);
            match (deny_hit, allow_hit) {
                (Some(d), Some(a)) => return Some(d < a),
                (Some(_), None) => return Some(false),
                (None, Some(_)) => return Some(true),
                (None, None) => {}
            }
        }

        // 工具级：deny 优先（fail-closed）；先查作用域键，再回退旧式全局键。
        let deny_key = self.key(tool, None);
        for k in [&deny_key, tool] {
            if file.deny.contains_key(k) && !Self::expired(&file, k) {
                return Some(false);
            }
        }
        let allow_key = self.key(tool, None);
        for k in [&allow_key, tool] {
            if !Self::expired(&file, k)
                && let Some(v) = file.allow.get(k)
            {
                return Some(*v);
            }
        }
        None
    }

    /// 记录工具级 allow 规则并原子落盘（unix 0600）。
    ///
    /// # Errors
    /// 读/序列化/写入失败时返回 [`PolicyPersistError`]。
    pub fn set_allow(&self, tool: &str) -> Result<(), PolicyPersistError> {
        let key = self.key(tool, None);
        self.mutate(move |f| {
            f.allow.insert(key.clone(), true);
            f.deny.remove(&key);
            f.created_at.insert(key, now_rfc3339());
        })
    }

    /// 记录工具级 deny 规则（含原因）并原子落盘。
    ///
    /// # Errors
    /// 同 [`Self::set_allow`]。
    pub fn set_deny(&self, tool: &str, reason: &str) -> Result<(), PolicyPersistError> {
        let reason = reason.to_string();
        let key = self.key(tool, None);
        self.mutate(move |f| {
            f.deny.insert(key.clone(), reason);
            f.allow.remove(&key);
            f.created_at.insert(key, now_rfc3339());
        })
    }

    /// 记录**路径级** allow 规则（`tool@前缀`），原子落盘。
    ///
    /// # Errors
    /// 同 [`Self::set_allow`]。
    pub fn set_allow_path(&self, tool: &str, prefix: &str) -> Result<(), PolicyPersistError> {
        let key = self.key(tool, Some(prefix));
        self.mutate(move |f| {
            // 与工具级 setter 的互斥清理对齐——路径级此前只 insert
            // 不清理对方表，查询时同长度冲突 deny 恒胜（`d < a` 等长 false），
            // 用户先 DenyAlways 后改主意 AllowAlways 被静默忽略。
            f.allow.insert(key.clone(), true);
            f.deny.remove(&key);
            f.created_at.insert(key, now_rfc3339());
        })
    }

    /// 记录**路径级** deny 规则，原子落盘。
    ///
    /// # Errors
    /// 同 [`Self::set_allow`]。
    pub fn set_deny_path(
        &self,
        tool: &str,
        prefix: &str,
        reason: &str,
    ) -> Result<(), PolicyPersistError> {
        let reason = reason.to_string();
        let key = self.key(tool, Some(prefix));
        self.mutate(move |f| {
            // 同上，写入 deny 同时清理 allow 同键。
            f.deny.insert(key.clone(), reason);
            f.allow.remove(&key);
            f.created_at.insert(key, now_rfc3339());
        })
    }

    fn mutate(&self, f: impl FnOnce(&mut PolicyFile)) -> Result<(), PolicyPersistError> {
        let _write_guard = POLICY_WRITE_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut file = match std::fs::symlink_metadata(self.path.as_std_path()) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(PolicyPersistError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "refusing to mutate symlink or non-regular policy.toml",
                    )));
                }
                if meta.len() > MAX_POLICY_FILE_BYTES {
                    return Err(PolicyPersistError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!(
                            "policy.toml exceeds {MAX_POLICY_FILE_BYTES} bytes limit ({} bytes)",
                            meta.len()
                        ),
                    )));
                }
                let text = crate::util::read_file_strict_bounded_utf8(
                    self.path.as_std_path(),
                    usize::try_from(MAX_POLICY_FILE_BYTES).unwrap_or(512 * 1024),
                )
                .map_err(PolicyPersistError::Io)?;
                toml::from_str::<PolicyFile>(&text)
                    .map_err(|e| PolicyPersistError::Parse(e.to_string()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => PolicyFile::default(),
            Err(e) => return Err(PolicyPersistError::Io(e)),
        };
        f(&mut file);
        let bytes = toml::to_string_pretty(&file)
            .map_err(|e| PolicyPersistError::Serialize(e.to_string()))?;
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent.as_std_path()).map_err(PolicyPersistError::Io)?;
        }
        // 0600 创建收敛到 util::fs_private（单一事实源；unix 下 OpenOptions
        // 原子指定 mode，避免"先写后 chmod"竞态，且对已存在的宽权限文件兜底收紧）。
        // tmp 名加 pid+原子计数——固定 `{path}.tmp`
        // 在多会话并发 mutate 时互相覆盖或让 rename 发布半写文件。
        let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tmp = Utf8PathBuf::from(format!(
            "{}.{}.{}.tmp",
            self.path.as_str(),
            std::process::id(),
            seq,
        ));
        let write_result =
            crate::util::fs_private::write_private(tmp.as_std_path(), bytes.as_bytes())
                .and_then(|()| std::fs::rename(tmp.as_std_path(), self.path.as_std_path()))
                .map_err(PolicyPersistError::Io);
        if write_result.is_err() {
            // 清理残留 tmp（best effort）
            drop(std::fs::remove_file(tmp.as_std_path()));
        } else {
            *self
                .cache
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
        write_result
    }
}

/// mutate 的 tmp 文件序号（tmp 名含 pid+序号，防并发覆盖）。
static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 当前 UTC 时间的 RFC3339 字符串（格式化失败时回退 epoch）。
fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allow_deny_roundtrip_and_overwrite() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = Utf8PathBuf::from_path_buf(tmp.path().join("policy.toml")).expect("utf8");
        let store = PolicyPersist::new(path);

        assert_eq!(store.decision_for("fs.write"), None);
        store.set_allow("fs.write").expect("set_allow");
        assert_eq!(store.decision_for("fs.write"), Some(true));
        store
            .set_deny("fs.write", "user declined")
            .expect("set_deny");
        assert_eq!(store.decision_for("fs.write"), Some(false));
        store.set_allow("shell.run").expect("allow shell");
        assert_eq!(store.decision_for("shell.run"), Some(true));
        assert_eq!(store.decision_for("fs.write"), Some(false));
    }

    #[test]
    fn missing_file_is_none() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = Utf8PathBuf::from_path_buf(tmp.path().join("none.toml")).expect("utf8");
        let store = PolicyPersist::new(path);
        assert_eq!(store.decision_for("any.tool"), None);
    }

    #[test]
    fn path_specificity_and_deny_priority() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = Utf8PathBuf::from_path_buf(tmp.path().join("p.toml")).expect("utf8");
        let store = PolicyPersist::new(path);
        store.set_allow("fs.write").expect("allow tool");
        store
            .set_allow_path("fs.write", "src/generated")
            .expect("allow path");
        store
            .set_deny_path("fs.write", "src/generated/internal", "no internal writes")
            .expect("deny path");

        // 工具级 allow 兜底
        assert_eq!(store.decision_for_path("fs.write", None), Some(true));
        assert_eq!(
            store.decision_for_path("fs.write", Some("src/main.rs")),
            Some(true)
        );
        // 命中 allow 路径前缀
        assert_eq!(
            store.decision_for_path("fs.write", Some("src/generated/a.rs")),
            Some(true)
        );
        // 更长 deny 前缀胜过较短 allow 前缀
        assert_eq!(
            store.decision_for_path("fs.write", Some("src/generated/internal/x.rs")),
            Some(false)
        );
        // deny 路径独立于 allow 表存在时同样生效
        assert_eq!(
            store.decision_for_path("shell.run", None),
            None,
            "未配置的工具不受影响"
        );
    }

    #[test]
    fn path_prefix_requires_component_boundary() {
        // 裸 starts_with 会使 `src/generated` 命中
        // 兄弟目录 `src/generated-evil/...`，前缀匹配须落在 `/` 组件边界
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = Utf8PathBuf::from_path_buf(tmp.path().join("p.toml")).expect("utf8");
        let store = PolicyPersist::new(path);
        store
            .set_allow_path("fs.write", "src/generated")
            .expect("allow path");

        assert_eq!(
            store.decision_for_path("fs.write", Some("src/generated-evil/x")),
            None,
            "兄弟目录前缀碰撞不得命中"
        );
        assert_eq!(
            store.decision_for_path("fs.write", Some("src/generated/x")),
            Some(true),
            "组件边界内的子路径正常命中"
        );
        assert_eq!(
            store.decision_for_path("fs.write", Some("src/generated")),
            Some(true),
            "与前缀完全相等的路径命中"
        );
    }

    /// workdir 作用域——项目 A 的 allow 规则不适用于项目 B 同名路径。
    #[test]
    fn workdir_scoped_rules_do_not_leak_across_projects() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = Utf8PathBuf::from_path_buf(tmp.path().join("policy.toml")).expect("utf8");
        // 项目 A：`/tmp/proj-a/src` 放行
        let store_a = PolicyPersist::with_workdir(path.clone(), Utf8PathBuf::from("/tmp/proj-a"));
        store_a
            .set_allow_path("fs.write", "src")
            .expect("allow in proj-a");
        assert_eq!(
            store_a.decision_for_path("fs.write", Some("src/main.rs")),
            Some(true),
            "项目 A 内命中"
        );

        // 项目 B：`/tmp/proj-b/src` 同名路径不得命中项目 A 的规则
        let store_b = PolicyPersist::with_workdir(path, Utf8PathBuf::from("/tmp/proj-b"));
        assert_eq!(
            store_b.decision_for_path("fs.write", Some("src/main.rs")),
            None,
            "跨项目同名路径不得误放行"
        );
    }

    /// 旧式无前缀键（历史 policy.toml）仍作为全局规则匹配（向后兼容）。
    #[test]
    fn legacy_unscoped_keys_still_match() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = Utf8PathBuf::from_path_buf(tmp.path().join("policy.toml")).expect("utf8");
        let store = PolicyPersist::with_workdir(path.clone(), Utf8PathBuf::from("/tmp/proj"));
        // 手工写入旧式无前缀键（模拟历史文件）
        store.set_allow("fs.read").expect("allow");
        // set_allow 现在写作用域键；验证旧式 `fs.read` 裸键仍被识别：
        // 直接改磁盘文件模拟历史数据
        let legacy = "fs.read";
        let mut file: PolicyFile =
            toml::from_str(&std::fs::read_to_string(&path).expect("read policy")).expect("parse");
        file.allow.remove(&store.key(legacy, None));
        file.allow.insert(legacy.to_string(), true);
        std::fs::write(&path, toml::to_string_pretty(&file).expect("serialize"))
            .expect("write legacy");
        assert_eq!(
            store.decision_for("fs.read"),
            Some(true),
            "旧式无前缀键仍作为全局规则匹配"
        );
    }

    /// TTL 过期规则惰性失效（`created_at` 超过 30 天后不再命中）。
    #[test]
    fn ttl_expired_rules_ignored() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = Utf8PathBuf::from_path_buf(tmp.path().join("policy.toml")).expect("utf8");
        let store = PolicyPersist::with_workdir(path.clone(), Utf8PathBuf::from("/tmp/proj"));
        store.set_allow("fs.read").expect("allow");
        // 篡改 created_at 为 31 天前 → 过期
        let key = store.key("fs.read", None);
        let mut file: PolicyFile =
            toml::from_str(&std::fs::read_to_string(&path).expect("read policy")).expect("parse");
        let expired = (time::OffsetDateTime::now_utc() - time::Duration::days(31))
            .format(&time::format_description::well_known::Rfc3339)
            .expect("fmt");
        file.created_at.insert(key.clone(), expired);
        std::fs::write(&path, toml::to_string_pretty(&file).expect("serialize"))
            .expect("write expired");
        assert_eq!(store.decision_for("fs.read"), None, "过期规则应惰性失效");
    }

    #[test]
    fn path_specificity_uses_normalized_length_and_blocks_dotdot_traversal() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = Utf8PathBuf::from_path_buf(tmp.path().join("policy.toml")).expect("utf8");
        let store = PolicyPersist::new(path);
        // `./src/` 未归一化长度 6，归一化后 `src` 长度 3；`src/a` 长度 5 必须胜出
        store.set_allow_path("fs.write", "./src/").expect("allow");
        store
            .set_deny_path("fs.write", "src/a", "deny subdir")
            .expect("deny");
        assert_eq!(
            store.decision_for_path("fs.write", Some("src/a/file.rs")),
            Some(false),
            "more specific normalized deny `src/a` must beat `./src/`"
        );
        // `src/../outside.rs` 归一化后落到 `outside.rs`，绝不可命中 `allow` 的 `src`
        assert_eq!(
            store.decision_for_path("fs.write", Some("src/../outside.rs")),
            None,
            "parent traversal must not match allowed prefix"
        );
    }
}
