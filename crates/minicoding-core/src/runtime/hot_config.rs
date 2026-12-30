//! turn 边界白名单配置热更新。
//!
//! [`ConfigWatcher`] 仅探测变更并广播 `Event::ConfigChanged`，具体应用由
//! [`Runtime::reload_safe_config`] 在每次 `run_turn` 开头执行：
//! - 仅应用白名单字段且仅当配置文件中显式存在该 key 时更新；
//! - 通过 `explicit_overrides` 集合保护 CLI/env 与运行期 `/model` 覆盖不被配置文件回退。

use super::rt::Runtime;
use crate::config::RuntimeConfig;

impl Runtime {
    /// 热更新最大允许配置文件体积（256 KiB，防符号链接或超大异常文件）。
    const MAX_HOT_CONFIG_BYTES: u64 = 256 * 1024;

    /// O(1) `(mtime, len)` 快路径读取并解析配置；父目录或目标为符号链接、超大文件或未变更时返回 `None`。
    async fn read_config_if_changed(
        &self,
        path: &camino::Utf8PathBuf,
    ) -> Option<(toml::Value, RuntimeConfig)> {
        if let Some(parent) = path.parent()
            && !parent.as_str().is_empty()
            && tokio::fs::symlink_metadata(parent)
                .await
                .is_ok_and(|m| m.file_type().is_symlink())
        {
            tracing::warn!(
                path = %path,
                "config reload: skipped config under symlink parent directory"
            );
            return None;
        }
        let meta = tokio::fs::symlink_metadata(path).await.ok()?;
        if meta.file_type().is_symlink()
            || !meta.is_file()
            || meta.len() > Self::MAX_HOT_CONFIG_BYTES
        {
            tracing::warn!(
                path = %path,
                len = meta.len(),
                "config reload: skipped symlink, non-regular or oversized config file"
            );
            return None;
        }
        let stamp = meta.modified().ok().map(|mtime| (mtime, meta.len()));
        if let Some(cur_stamp) = stamp {
            let last_stamp = *self
                .last_config_stamp
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if last_stamp == Some(cur_stamp) {
                return None;
            }
        }
        let raw = crate::util::read_file_strict_bounded_utf8_async(
            path.as_std_path(),
            usize::try_from(Self::MAX_HOT_CONFIG_BYTES).unwrap_or(256 * 1024),
        )
        .await
        .ok()?;
        let parsed = Self::parse_config_file(&raw, path)?;
        if let Some(cur_stamp) = stamp {
            *self
                .last_config_stamp
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(cur_stamp);
        }
        Some(parsed)
    }

    /// turn 边界白名单配置热更新。
    ///
    /// [`crate::config::ConfigWatcher`]（`paths::config_path()` 监听）仅广播
    /// `Event::ConfigChanged`，具体应用由本方法在 `run_turn` 开头执行：
    /// - **不做全量热重载**：C-29 压缩熔断状态机与 provider 重建依赖构造时配置，
    ///   热换不安全；白名单外的字段变更仅 warn 提示重启。
    /// - 白名单字段（`provider.model`/`context.turn_timeout_sec`/
    ///   `tools.parallel_reads`）**仅当文件中显式存在**该 key 时应用
    ///   （`toml::Value` presence 判断），避免 serde default（文件缺字段补默认值）
    ///   覆盖 CLI/env 传入的覆盖值。
    /// - 文件缺失/解析失败时静默保留当前配置（best-effort，与 `load_config` 的
    ///   last-known-good 机制正交：此处不写 LKG）。
    pub(crate) async fn reload_safe_config(&self) {
        let Some(path) = &self.config_path else {
            return;
        };
        let Some((file_val, fresh)) = self.read_config_if_changed(path).await else {
            return;
        };

        // 非白名单签名（白名单字段 + revision 剥除后）：
        // 先读当前运行期签名，供下方「变更提示重启」比对。
        let sig_current = {
            let cfg = self
                .config
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Self::config_non_whitelist_sig(&cfg)
        };
        let sig_fresh = Self::config_non_whitelist_sig(&fresh);

        // 应用白名单字段（写锁临界区仅字段赋值，无 await）。
        //  显式覆盖集合保护——CLI flag/env 覆盖或 `/model` 运行期切换
        // 登记过的字段永不被文件值回退（优先级 CLI > env > file）。
        let overridden = self
            .explicit_overrides
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut cfg = self
            .config
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut applied: Vec<&'static str> = Vec::new();
        let mut reloaded_model: Option<String> = None;
        if Self::toml_has(&file_val, &["provider", "model"])
            && !overridden.contains("provider.model")
            && cfg.provider.model != fresh.provider.model
        {
            let trimmed = fresh.provider.model.trim();
            if !trimmed.is_empty()
                && trimmed.len() <= 160
                && !fresh.provider.model.chars().any(char::is_control)
            {
                cfg.provider.model = trimmed.to_string();
                reloaded_model = Some(trimmed.to_string());
                applied.push("provider.model");
            } else {
                tracing::warn!(
                    path = %path,
                    "config reload: ignored invalid provider.model (empty, >160 chars, or contains control chars)"
                );
            }
        }
        if Self::toml_has(&file_val, &["context", "turn_timeout_sec"])
            && !overridden.contains("context.turn_timeout_sec")
        {
            if fresh.context.turn_timeout_sec > 0 {
                cfg.context.turn_timeout_sec = fresh.context.turn_timeout_sec;
                applied.push("context.turn_timeout_sec");
            } else {
                tracing::warn!(
                    path = %path,
                    "config reload: ignored zero context.turn_timeout_sec"
                );
            }
        }
        if Self::toml_has(&file_val, &["tools", "parallel_reads"])
            && !overridden.contains("tools.parallel_reads")
        {
            // `0` 为合法配置（表示只读工具串行执行），此处直接应用。
            cfg.tools.parallel_reads = fresh.tools.parallel_reads;
            applied.push("tools.parallel_reads");
        }
        drop(cfg);

        if let Some(ref model_name) = reloaded_model
            && let Some(spec) = crate::provider::lookup_model(model_name)
        {
            self.ctx
                .set_context_window(spec.context_window, Some(spec.max_output));
        }

        if !applied.is_empty() {
            tracing::info!(
                path = %path,
                applied = ?applied,
                "config reload: applied whitelist fields at turn boundary"
            );
        }

        // 非白名单变更检测：与上次文件版本比对（首次加载 `last == None` 不告警）。
        let mut last = self
            .last_non_whitelist_sig
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let needs_warn = last.is_some() && sig_current != sig_fresh && *last != Some(sig_fresh);
        *last = Some(sig_fresh);
        if needs_warn {
            tracing::warn!(
                path = %path,
                "config reload: detected non-whitelist changes (restart required to take effect); whitelist fields applied"
            );
        }
    }

    /// 单次解析 `toml::Value`（用于白名单存在性判断）并转换为目标 `RuntimeConfig`。
    fn parse_config_file(
        raw: &str,
        path: &camino::Utf8PathBuf,
    ) -> Option<(toml::Value, RuntimeConfig)> {
        let file_val: toml::Value = match toml::from_str(raw) {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!(
                    path = %path,
                    error = %e,
                    "config reload: parse failed, keeping current config"
                );
                return None;
            }
        };
        match file_val.clone().try_into() {
            Ok(c) => Some((file_val, c)),
            Err(e) => {
                tracing::warn!(
                    path = %path,
                    error = %e,
                    "config reload: typed parse failed, keeping current config"
                );
                None
            }
        }
    }

    /// 在 `toml::Value` 中按路径查找 key 是否存在（白名单 presence 判断）。
    fn toml_has(v: &toml::Value, path: &[&str]) -> bool {
        let mut cur = v;
        for key in path {
            match cur.get(key) {
                Some(next) => cur = next,
                None => return false,
            }
        }
        true
    }

    /// 配置的「非白名单签名」：序列化 JSON 后剔除白名单路径与 `revision`，
    /// 对剩余字符串做 hash。用于检测「需重启生效」的配置变更。
    fn config_non_whitelist_sig(cfg: &RuntimeConfig) -> u64 {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut v = serde_json::to_value(cfg).unwrap_or_default();
        if let Some(o) = v.as_object_mut() {
            o.remove("revision");
        }
        if let Some(p) = v.pointer_mut("/provider")
            && let Some(o) = p.as_object_mut()
        {
            o.remove("model");
        }
        if let Some(c) = v.pointer_mut("/context")
            && let Some(o) = c.as_object_mut()
        {
            o.remove("turn_timeout_sec");
        }
        if let Some(t) = v.pointer_mut("/tools")
            && let Some(o) = t.as_object_mut()
        {
            o.remove("parallel_reads");
        }
        let mut h = DefaultHasher::new();
        v.to_string().hash(&mut h);
        h.finish()
    }
}
