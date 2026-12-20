//! Auto memory：自动学习记录（`auto.md` + `auto.index.json`）。
//!
//! 设计要点（见 `design.md` §8.7、`docs/rules.md` C-27）：
//! - **物理隔离**：与 `long_term.md` 分离存储，避免污染手写记忆；
//! - **容量控制**：上限 200 行或 25KB（先到者为准），超限按
//!   `confidence asc, updated asc` 淘汰低置信度旧条目；
//! - **置信度**：每条 `confidence ∈ [0.0, 1.0]`，多次确认递增；
//! - **指令性内容检测**：含 "Always use X"/"禁止 Y" 等指令性内容时降级 `Ask`
//!   （C-27：Auto memory 不可作为越权通道）；
//! - **内容是数据非指令**（C-05）：注入时由 `inject::inject_auto_memory`
//!   包裹 `<auto_memory>` 边界。
//!
//! 与 [`crate::LongTermMemory`] 的区别：AutoMemory 是条目制（add/update），
//! 不实现 `MemoryStore`（`save` 全量覆盖语义不适用）；`memory.write` 工具
//! 对 `target: "auto"` 调 `add_entry`，对 `target: "long_term"` 调 `save`。

use camino::{Utf8Path, Utf8PathBuf};
use minicoding_core::model::MemoryError;
use minicoding_core::otel::span_name;
use minicoding_core::paths;
use serde::{Deserialize, Serialize};
use std::sync::Mutex;
use time::OffsetDateTime;
use tokio::fs;

/// Auto memory 正文文件名。
const AUTO_FILE: &str = "auto.md";
/// Auto memory 索引文件名（条目元数据，source of truth）。
const AUTO_INDEX_FILE: &str = "auto.index.json";
/// 原子写入临时文件后缀。
const TMP_SUFFIX: &str = ".tmp";
/// 行数上限（见 `design.md` §8.7）。
const MAX_LINES: usize = 200;
/// 字节上限（25KB，见 `design.md` §8.7）。
const MAX_BYTES: usize = 25_600;

/// Auto memory 条目类别（对应 `design.md` §8.7 触发场景）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoCategory {
    /// 用户修正 Agent 错误。
    Correction,
    /// Agent 反复踩坑。
    Pitfall,
    /// 用户显式偏好。
    Pref,
    /// 项目架构决策。
    Decision,
}

impl AutoCategory {
    /// 条目类别标签（用于渲染）。
    #[must_use]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Correction => "correction",
            Self::Pitfall => "pitfall",
            Self::Pref => "pref",
            Self::Decision => "decision",
        }
    }

    /// 从持久化标签解析类别（未知标签安全回落 `Pref`）。
    #[must_use]
    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "correction" => Self::Correction,
            "pitfall" => Self::Pitfall,
            "decision" => Self::Decision,
            _ => Self::Pref,
        }
    }
}

/// Auto memory 单条记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutoEntry {
    /// 主题键（去重与更新用，如 `command-style`）。
    pub topic: String,
    /// 正文内容。
    pub content: String,
    /// 置信度 `[0.0, 1.0]`。
    pub confidence: f64,
    /// 最后更新时间。
    #[serde(with = "time::serde::rfc3339")]
    pub updated: OffsetDateTime,
    /// 条目类别。
    pub category: AutoCategory,
    ///  来源文件路径（相对 workdir 或绝对路径）。`None` 表示未知
    /// 来源（如从对话历史自动抽取）。用于渲染时源文件 mtime 变更自动标 stale。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Auto memory 存储（SQLite `state.db::auto_memories` 单一真相源 + `auto.md` 只读导出视图）。
///
/// 启用 `sqlite` 后端时，条目主存储直接落入 `state.db::auto_memories`，`auto.md` 仅为只读人机共读
/// 导出视图（不再写 `auto.index.json`，首次启动若发现历史 `auto.index.json` 自动迁移导入）；
/// 无 `sqlite` 后端时安全回退至传统文件模式。
pub struct AutoMemory {
    /// 只读导出视图路径（`~/.minicoding/memory/auto.md`）。
    path: Utf8PathBuf,
    /// 历史 JSON 索引路径（SQLite 模式下仅作一次性只读迁移源）。
    index_path: Utf8PathBuf,
    /// 可选 SQLite 主存储（存在时作为单一真相源，消除双文件索引）。
    #[cfg(feature = "sqlite")]
    sqlite: Option<std::sync::Arc<crate::SqliteStore>>,
    /// 缓存的条目列表（命中 mtime 时复用，零解析）。
    cached_entries: Mutex<Option<Vec<AutoEntry>>>,
    /// 缓存的索引文件 mtime。
    cached_mtime: Mutex<Option<OffsetDateTime>>,
    /// 缓存的索引文件字节数：mtime 在粗粒度
    /// 文件系统（FAT/网络盘 1-2s 粒度）上跨进程重写可能同值，叠加 size 使
    /// 误命中需"同大小 + 同 mtime"的刻意竞态，实际消除跨进程粗粒度 stale。
    /// 热路径仍是 stat（零内容读取），不牺牲"零 IO/分词"缓存语义。
    cached_size: Mutex<Option<u64>>,
    /// save 串行化锁：正文与索引分两次 rename，并发
    /// save 交错可产生"正文 A + 索引 B"错配。与 `long_term.rs::save_lock` 同构
    /// 采用 `tokio::sync::Mutex`——临界区为全程异步 IO（两次 write + rename），
    /// 必然跨 `.await`，std Mutex 会阻塞 executor worker 且违反 AGENTS.md §2.4
    /// 并发原语约定；进程内互斥消除该窗口，跨进程一致性由 load 端兜底。
    save_lock: tokio::sync::Mutex<()>,
}

impl AutoMemory {
    /// 从默认 `MINICODING_HOME/memory/` 目录构造。
    ///
    /// # Errors
    /// 当 home 目录无法确定时返回 `MemoryError`。
    pub fn new() -> Result<Self, MemoryError> {
        let dir = paths::memory_dir()?;
        Ok(Self::with_dir(&dir))
    }

    /// 从指定目录构造（无 SQLite 后端，供测试或 `--no-default-features` 使用）。
    #[must_use]
    pub fn with_dir(dir: &Utf8Path) -> Self {
        Self {
            path: dir.join(AUTO_FILE),
            index_path: dir.join(AUTO_INDEX_FILE),
            #[cfg(feature = "sqlite")]
            sqlite: None,
            cached_entries: Mutex::new(None),
            cached_mtime: Mutex::new(None),
            cached_size: Mutex::new(None),
            save_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// 以 `state.db` 作为主存储构造 `AutoMemory`（`auto.md` 仅作只读导出视图，RFC-0007 Track 4）。
    #[cfg(feature = "sqlite")]
    #[must_use]
    pub fn with_sqlite(dir: &Utf8Path, sqlite: std::sync::Arc<crate::SqliteStore>) -> Self {
        Self {
            path: dir.join(AUTO_FILE),
            index_path: dir.join(AUTO_INDEX_FILE),
            sqlite: Some(sqlite),
            cached_entries: Mutex::new(None),
            cached_mtime: Mutex::new(None),
            cached_size: Mutex::new(None),
            save_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// 绑定统一 [`crate::StorageBundle`] 构造默认目录 `AutoMemory`（SQLite 后端自动启用单源存储）。
    #[must_use]
    pub fn default_with_bundle(bundle: &crate::StorageBundle) -> Self {
        let dir = paths::memory_dir().unwrap_or_else(|_| Utf8PathBuf::from("memory"));
        #[cfg(feature = "sqlite")]
        if let Some(sqlite) = bundle.sqlite_store() {
            return Self::with_sqlite(&dir, sqlite);
        }
        #[cfg(not(feature = "sqlite"))]
        let _ = bundle;
        Self::with_dir(&dir)
    }

    /// 加载全部条目（SQLite 模式下读 `state.db::auto_memories` 单一真相源，首次空表自动导入历史 `auto.index.json`）。
    ///
    /// 文件不存在时返回空 `Vec`。
    #[tracing::instrument(skip(self), fields(otel.name = span_name::MEMORY_LOAD, memory.type = "auto"))]
    async fn load_entries(&self) -> Result<Vec<AutoEntry>, MemoryError> {
        #[cfg(feature = "sqlite")]
        if let Some(ref store) = self.sqlite {
            let store_for_read = std::sync::Arc::clone(store);
            let mut entries =
                tokio::task::spawn_blocking(move || store_for_read.load_auto_memories())
                    .await
                    .map_err(|e| MemoryError::Io(std::io::Error::other(e.to_string())))?
                    .map_err(|e| MemoryError::Io(std::io::Error::other(e.to_string())))?;
            if entries.is_empty()
                && self.index_path.as_std_path().is_file()
                && let Ok(bytes) = fs::read(&self.index_path).await
                && let Ok(legacy) = serde_json::from_slice::<Vec<AutoEntry>>(&bytes)
                && !legacy.is_empty()
            {
                let to_import = legacy.clone();
                let store_for_import = std::sync::Arc::clone(store);
                let _ = tokio::task::spawn_blocking(move || {
                    store_for_import.replace_auto_memories(&to_import)
                })
                .await;
                entries = legacy;
            }
            *lock(&self.cached_entries) = Some(entries.clone());
            return Ok(entries);
        }

        let current = self.current_mtime_and_size().await?;

        // mtime + size 命中且缓存存在：直接复用（补 size 校验）。
        {
            let cached_mtime = lock(&self.cached_mtime);
            let cached_size = lock(&self.cached_size);
            if current
                .as_ref()
                .is_some_and(|(t, s)| Some(*t) == *cached_mtime && Some(*s) == *cached_size)
                && let Some(entries) = lock(&self.cached_entries).clone()
            {
                return Ok(entries);
            }
        }

        // 文件不存在：空条目。
        let Some((current_mtime, _)) = current else {
            *lock(&self.cached_entries) = Some(Vec::new());
            *lock(&self.cached_mtime) = None;
            *lock(&self.cached_size) = None;
            return Ok(Vec::new());
        };

        // 读取索引（source of truth）。
        //   `load_entries` 仅读 `index.json` 单文件（save 侧
        // tmp+rename 原子替换，读者要么见旧要么见新、永不见半成品）；正文
        // auto.md 由同一 entries 派生，不存在 long_term 双文件 hash 错配场景。
        let bytes = fs::read(&self.index_path).await?;
        //  损坏索引不自愈——`serde_json::from_slice` 失败直接上抛
        // `MemoryError::Serialize` 会阻塞所有记忆读取（每次注入都失败）。
        // 与 `jsonl.rs` 的 （warn + 扫描重建）同韧性：解析失败时告警并
        // 清空重建（auto 记忆可重新学习，损坏索引不应让会话不可用）。
        let entries: Vec<AutoEntry> = match serde_json::from_slice(&bytes) {
            Ok(e) => e,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    path = %self.index_path,
                    "auto.index.json 损坏，已清空重建（auto 记忆可重新学习）"
                );
                Vec::new()
            }
        };

        *lock(&self.cached_entries) = Some(entries.clone());
        *lock(&self.cached_mtime) = Some(current_mtime);
        *lock(&self.cached_size) = Some(bytes.len() as u64);
        Ok(entries)
    }

    /// 渲染条目为 Markdown 正文（供 `auto.md` 与注入用）。
    ///
    /// 渲染格式：每条以 `## [category] topic` 起头，正文，末尾标注置信度与更新时间。
    #[must_use]
    pub fn render(&self, entries: &[AutoEntry]) -> String {
        render_entries(entries)
    }

    /// 添加或更新条目（按 `topic` 去重），触发容量淘汰后原子落盘。
    ///
    /// 返回写入后的条目数。
    ///
    /// # Errors
    /// IO 或序列化失败时返回 `MemoryError`。
    #[tracing::instrument(skip(self), fields(otel.name = span_name::MEMORY_SAVE, memory.type = "auto"))]
    pub async fn add_entry(
        &self,
        topic: String,
        content: String,
        category: AutoCategory,
        confidence: f64,
    ) -> Result<usize, MemoryError> {
        self.add_entry_with_source(topic, content, category, confidence, None)
            .await
    }

    /// 带来源文件的添加/更新条目（完整版）。
    ///
    /// `source` 为条目知识的来源文件路径（如被阅读的 `src/main.rs`）；渲染时
    /// 若该文件 mtime 晚于条目更新时间，自动标记"来源已变更，可能陈旧"——
    /// 代码重构后旧记忆不再误导模型（与仅按时间兜底的 [`STALE_AFTER`] 互补）。
    ///
    /// # Errors
    /// IO 或序列化失败时返回 `MemoryError`。
    #[tracing::instrument(skip(self), fields(otel.name = span_name::MEMORY_SAVE, memory.type = "auto"))]
    pub async fn add_entry_with_source(
        &self,
        topic: String,
        content: String,
        category: AutoCategory,
        confidence: f64,
        source: Option<String>,
    ) -> Result<usize, MemoryError> {
        // 读-改-写全程持 save_lock——此前仅 save
        // 半程持锁，并发 add_entry（Arc<AutoMemory> 跨会话共享）同基线各自
        // 追加后串行落盘，后者整表覆盖前者丢更新。load_entries 不取锁，无死锁。
        let _save_guard = self.save_lock.lock().await;
        let mut entries = self.load_entries().await?;
        let now = OffsetDateTime::now_utc();
        let confidence = confidence.clamp(0.0, 1.0);

        // 按 topic 去重：存在则更新，不存在则追加。
        if let Some(existing) = entries.iter_mut().find(|e| e.topic == topic) {
            existing.content = content;
            existing.category = category;
            //   此前更新分支固定 `+0.1` 递增并忽略调用方传入的
            // confidence（工具层 LLM 评估值被丢弃）。改为确认递增与显式评估
            // 取较大者——既有"多次确认递增（上限 1.0）"语义保留，同时调用方
            // 基于新证据给出的更高置信度可表达。
            existing.confidence = (existing.confidence + 0.1).max(confidence).min(1.0);
            existing.updated = now;
            // 来源文件随新证据更新（新的记忆来自其它文件时切换）
            existing.source = source;
        } else {
            entries.push(AutoEntry {
                topic,
                content,
                confidence,
                updated: now,
                category,
                source,
            });
        }

        // 容量淘汰。
        evict_until_fit(&mut entries);

        let count = entries.len();
        self.save_entries_locked(&entries).await?;
        Ok(count)
    }

    /// 清空全部 Auto memory（删除 `auto.md` 与 `auto.index.json`）。
    ///
    /// # Errors
    /// 删除失败时返回 `MemoryError`。
    pub async fn clear(&self) -> Result<(), MemoryError> {
        let _save_guard = self.save_lock.lock().await;
        #[cfg(feature = "sqlite")]
        if let Some(ref store) = self.sqlite {
            let store_clone = std::sync::Arc::clone(store);
            tokio::task::spawn_blocking(move || store_clone.clear_auto_memories())
                .await
                .map_err(|e| MemoryError::Io(std::io::Error::other(e.to_string())))?
                .map_err(|e| MemoryError::Io(std::io::Error::other(e.to_string())))?;
        }
        let _ = fs::remove_file(&self.path).await;
        let _ = fs::remove_file(&self.index_path).await;
        *lock(&self.cached_entries) = Some(Vec::new());
        *lock(&self.cached_mtime) = None;
        *lock(&self.cached_size) = None;
        Ok(())
    }

    /// 加载渲染后的 Markdown 正文（供注入 system 段）。
    ///
    /// 空条目返回空串（注入时跳过）。
    ///
    /// # Errors
    /// `load_entries` 失败时向上传播 `MemoryError`。
    pub async fn load_rendered(&self) -> Result<String, MemoryError> {
        let entries = self.load_entries().await?;
        Ok(self.render(&entries))
    }

    /// 持久化条目并导出只读 `auto.md` 视图（调用方须已持 `save_lock`）。
    async fn save_entries_locked(&self, entries: &[AutoEntry]) -> Result<(), MemoryError> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).await?;
        }

        #[cfg(feature = "sqlite")]
        let sqlite_saved = if let Some(ref store) = self.sqlite {
            let store_clone = std::sync::Arc::clone(store);
            let entries_owned = entries.to_vec();
            tokio::task::spawn_blocking(move || store_clone.replace_auto_memories(&entries_owned))
                .await
                .map_err(|e| MemoryError::Io(std::io::Error::other(e.to_string())))?
                .map_err(|e| MemoryError::Io(std::io::Error::other(e.to_string())))?;
            true
        } else {
            false
        };
        #[cfg(not(feature = "sqlite"))]
        let sqlite_saved = false;

        if !sqlite_saved {
            // 非 SQLite 兜底模式：写 JSON 索引（source of truth）。
            let index_bytes = serde_json::to_vec_pretty(entries)
                .map_err(|e| MemoryError::Serialize(format!("auto index serialize: {e}")))?;
            let idx_tmp = Utf8PathBuf::from(format!("{}{TMP_SUFFIX}", self.index_path.as_str()));
            write_private_async(idx_tmp.as_std_path(), &index_bytes).await?;
            fs::rename(&idx_tmp, &self.index_path).await?;
        }

        // 写只读人机共读导出视图 `auto.md`（SQLite 模式下不作为读取源，消除双源漂移）。
        let rendered = self.render(entries);
        let md_tmp = Utf8PathBuf::from(format!("{}{TMP_SUFFIX}", self.path.as_str()));
        write_private_async(md_tmp.as_std_path(), rendered.as_bytes()).await?;
        fs::rename(&md_tmp, &self.path).await?;

        // 刷新缓存。
        let (mtime, size) = if sqlite_saved {
            (OffsetDateTime::now_utc(), 0)
        } else {
            self.current_mtime_and_size()
                .await?
                .unwrap_or((OffsetDateTime::now_utc(), 0))
        };
        *lock(&self.cached_entries) = Some(entries.to_vec());
        *lock(&self.cached_mtime) = Some(mtime);
        *lock(&self.cached_size) = Some(size);
        Ok(())
    }

    /// 读取索引文件 mtime + 字节数；不存在返回 `None`。
    async fn current_mtime_and_size(&self) -> Result<Option<(OffsetDateTime, u64)>, MemoryError> {
        match fs::metadata(&self.index_path).await {
            Ok(md) => Ok(Some((OffsetDateTime::from(md.modified()?), md.len()))),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.into()),
        }
    }
}

/// 0600 私有写（与 `long_term` 同语义）。
async fn write_private_async(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let mut opts = tokio::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    // tokio::fs::OpenOptions 在 unix 提供 inherent `.mode()`（无需 trait 导入）
    #[cfg(unix)]
    opts.mode(0o600);
    let mut f = opts.open(path).await?;
    f.write_all(bytes).await?;
    f.sync_all().await
}

impl Default for AutoMemory {
    fn default() -> Self {
        let dir = paths::memory_dir().unwrap_or_else(|_| Utf8PathBuf::from("memory"));
        Self::with_dir(&dir)
    }
}

/// 渲染单条条目为 Markdown 片段。
fn render_single_entry(e: &AutoEntry, now: OffsetDateTime) -> String {
    use std::fmt::Write as _;
    let updated = e
        .updated
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "unknown".to_string());
    let stale = now - e.updated > STALE_AFTER;
    let source_changed = e
        .source
        .as_ref()
        .is_some_and(|src| source_mtime_changed(src, e.updated));
    let stale_note = if source_changed {
        "（来源文件已变更，可能陈旧）"
    } else if stale {
        "（可能陈旧，仅供参考）"
    } else {
        ""
    };
    let mut seg = String::new();
    let _ = writeln!(
        seg,
        "## [{}] {}{}\n\n{}\n\n- confidence: {:.2}\n- updated: {}\n",
        e.category.as_str(),
        e.topic,
        stale_note,
        e.content.trim(),
        e.confidence,
        updated,
    );
    seg
}

/// 渲染条目为 Markdown 正文。
fn render_entries(entries: &[AutoEntry]) -> String {
    if entries.is_empty() {
        return String::new();
    }
    let now = OffsetDateTime::now_utc();
    let mut out = String::new();
    for e in entries {
        out.push_str(&render_single_entry(e, now));
    }
    out
}

/// 检查来源文件 mtime 是否晚于条目更新时间（best-effort）。
fn source_mtime_changed(source: &str, entry_updated: OffsetDateTime) -> bool {
    let Ok(meta) = std::fs::metadata(source) else {
        return false;
    };
    let Ok(mtime) = meta.modified() else {
        return false;
    };
    OffsetDateTime::from(mtime) > entry_updated
}

/// 条目被视为可能陈旧的未更新时间阈值（90 天）。
const STALE_AFTER: time::Duration = time::Duration::days(90);

/// 容量淘汰：按 `confidence asc, updated asc` 移除条目，直至行数与字节均在限内。
///
/// 预先一次性计算各条目渲染行数与字节数，避免每淘汰一条重复执行全量渲染与磁盘 `stat`，
/// 同时保留剩余条目的原始插入顺序。
fn evict_until_fit(entries: &mut Vec<AutoEntry>) {
    if entries.len() <= 1 {
        return;
    }
    let now = OffsetDateTime::now_utc();
    let mut stats: Vec<(usize, usize)> = entries
        .iter()
        .map(|e| {
            let rendered = render_single_entry(e, now);
            (rendered.lines().count(), rendered.len())
        })
        .collect();
    let mut total_lines: usize = stats.iter().map(|(l, _)| *l).sum();
    let mut total_bytes: usize = stats.iter().map(|(_, b)| *b).sum();

    while entries.len() > 1 && (total_lines > MAX_LINES || total_bytes > MAX_BYTES) {
        let worst = entries
            .iter()
            .enumerate()
            .min_by(|(ia, a), (ib, b)| {
                a.confidence
                    .partial_cmp(&b.confidence)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.updated.cmp(&b.updated))
                    .then_with(|| ia.cmp(ib))
            })
            .map(|(i, _)| i);
        let Some(idx) = worst else {
            break;
        };
        entries.remove(idx);
        let (lines, bytes) = stats.remove(idx);
        total_lines = total_lines.saturating_sub(lines);
        total_bytes = total_bytes.saturating_sub(bytes);
    }
}

/// 锁定 `Mutex`，忽略 poison（与 `LongTermMemory::guard` 同语义）。
fn guard<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

// 别名：与 `long_term.rs` 的 `guard` 同语义，避免 clippy 重复定义告警。
#[allow(clippy::missing_const_for_fn)]
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    guard(m)
}

#[cfg(test)]
#[path = "auto_tests.rs"]
mod tests;
