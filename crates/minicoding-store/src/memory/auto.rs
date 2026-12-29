//! Auto memory：跨会话统一结构化记忆（必选 SQLite `state.db::auto_memories` 单一真相源，零 `auto.md` 磁盘双写）。
//!
//! 设计要点（见 `docs/data-model.md` 与 `docs/rules.md` C-27）：
//! - **单一真相源**：统一收口原 `long_term.md` 与 `auto.md` 双写，所有读写直连 SQLite `auto_memories`；首次空表时自动幂等迁移历史 `auto.index.json` / `long_term.md`；
//! - **按需渐进披露**：默认提供紧凑主题索引指针表（`load_index`：topic + category + 一行摘要），全文由 `memory.read` 或 `@memory` FTS5 BM25 按需拉取；
//! - **容量控制**：上限 200 行或 25KB（先到者为准），超限按 `confidence asc, updated asc` 淘汰低置信度旧条目；
//! - **置信度**：每条 `confidence ∈ [0.0, 1.0]`，多次确认递增；
//! - **指令性内容检测**：含 "Always use X"/"禁止 Y" 等指令性内容时降级 `Ask`（C-27）；
//! - **内容是数据非指令**（C-05）：注入时由 `inject::inject_auto_memory` 包裹 `<auto_memory>` 边界。

use camino::{Utf8Path, Utf8PathBuf};
use minicoding_core::model::MemoryError;
use minicoding_core::otel::span_name;
use minicoding_core::paths;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use tokio::fs;

/// 历史只读导出文件名（不再写入，仅在 `clear()` 时顺带清理旧残留）。
const LEGACY_AUTO_FILE: &str = "auto.md";
/// Auto memory 历史索引文件名（仅作一次性只读迁移源）。
const AUTO_INDEX_FILE: &str = "auto.index.json";
/// 历史手写长期记忆文件名（仅作一次性只读迁移源，自动导入 SQLite `auto_memories`）。
const LEGACY_LONG_TERM_FILE: &str = "long_term.md";
/// 行数上限。
const MAX_LINES: usize = 200;
/// 字节上限（25 KiB）。
const MAX_BYTES: usize = 25_600;
/// 主题索引指针表中每条记忆的单行摘要最大字符数。
const INDEX_SUMMARY_MAX_CHARS: usize = 100;

/// Auto memory 条目类别。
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

/// 历史 `auto.index.json` / `long_term.md` 一次性迁移最大读取字节数（512 KiB，拒绝符号链接防越界/OOM，C-03/C-07）。
const MAX_LEGACY_MEMORY_BYTES: u64 = 512 * 1024;

async fn read_legacy_memory_file_safe(path: &Utf8Path) -> Option<Vec<u8>> {
    let meta = fs::symlink_metadata(path.as_std_path()).await.ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_LEGACY_MEMORY_BYTES {
        tracing::warn!(
            path = %path,
            len = meta.len(),
            "skipped legacy memory migration source (symlink, non-regular, or exceeds cap)"
        );
        return None;
    }
    let path_owned = path.as_std_path().to_path_buf();
    let cap = usize::try_from(MAX_LEGACY_MEMORY_BYTES).unwrap_or(512 * 1024);
    tokio::task::spawn_blocking(move || {
        let mut f = std::fs::File::open(path_owned).ok()?;
        let (bytes, truncated) = minicoding_core::util::read_std_pipe_capped(&mut f, cap);
        (!truncated).then_some(bytes)
    })
    .await
    .ok()
    .flatten()
}

/// Auto memory 存储（必选 SQLite `auto_memories` 单一真相源，零磁盘 `auto.md` 双写）。
///
/// 条目主存储恒为 SQLite（持久化 `state.db` 或隔离测试用内存 SQLite）；首次空表若发现历史
/// `auto.index.json` 或 `long_term.md` 自动一次性迁移导入，平时不再产生任何辅助 Markdown 写盘。
pub struct AutoMemory {
    /// 历史 `auto.md` 路径（不再写入，仅在 `clear()` 时顺带清理旧文件）。
    legacy_auto_md_path: Utf8PathBuf,
    /// 历史 JSON 索引路径（仅作一次性只读迁移源，不再写入）。
    index_path: Utf8PathBuf,
    /// 历史 `long_term.md` 路径（仅作一次性只读迁移源，空表时自动导入 SQLite `auto_memories`）。
    legacy_long_term_path: Utf8PathBuf,
    /// SQLite 主存储（持久化 `state.db` 或内存实例，单一真相源）。
    sqlite: std::sync::Arc<crate::SqliteStore>,
    /// 串行化并发读-改-写，避免跨会话并发 `add_entry` 丢更新。
    save_lock: tokio::sync::Mutex<()>,
}

impl AutoMemory {
    /// 从默认 `MINICODING_HOME/memory/` 目录构造（独立内存 SQLite 兜底，零 panic；生产请优先使用 [`Self::default_with_bundle`]）。
    ///
    /// # Errors
    /// 当 home 目录无法确定或内置内存 SQLite 初始化失败时返回 `MemoryError`。
    pub fn new() -> Result<Self, MemoryError> {
        let dir = paths::memory_dir()?;
        let sqlite = crate::SqliteStore::in_memory()
            .map_err(|e| MemoryError::Io(std::io::Error::other(e.to_string())))?;
        Ok(Self::with_sqlite(&dir, std::sync::Arc::new(sqlite)))
    }

    /// 从指定目录构造（使用隔离的内存 SQLite 主存储，保留历史 `auto.index.json` / `long_term.md` 一次性只读导入）。
    ///
    /// # Panics
    /// 当内置内存 SQLite 实例无法初始化时 panic（仅发生在进程内存耗尽等极端故障）。
    #[must_use]
    pub fn with_dir(dir: &Utf8Path) -> Self {
        let sqlite = crate::SqliteStore::in_memory().map_or_else(
            |e| panic!("in-memory sqlite for AutoMemory failed: {e}"),
            std::sync::Arc::new,
        );
        Self::with_sqlite(dir, sqlite)
    }

    /// 以 `state.db` 作为主存储构造 `AutoMemory`（SQLite 单一真相源，零 `auto.md` 磁盘双写）。
    #[must_use]
    pub fn with_sqlite(dir: &Utf8Path, sqlite: std::sync::Arc<crate::SqliteStore>) -> Self {
        Self {
            legacy_auto_md_path: dir.join(LEGACY_AUTO_FILE),
            index_path: dir.join(AUTO_INDEX_FILE),
            legacy_long_term_path: dir.join(LEGACY_LONG_TERM_FILE),
            sqlite,
            save_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// 绑定统一 [`crate::StorageBundle`] 构造默认目录 `AutoMemory`（共享 `state.db::auto_memories` 单一真相源）。
    #[must_use]
    pub fn default_with_bundle(bundle: &crate::StorageBundle) -> Self {
        let dir = paths::memory_dir().unwrap_or_else(|_| Utf8PathBuf::from("memory"));
        if let Some(sqlite) = bundle.sqlite_store() {
            return Self::with_sqlite(&dir, sqlite);
        }
        Self::with_dir(&dir)
    }

    /// 加载全部条目（直读 SQLite `auto_memories` 单一真相源，首次空表自动一次性导入历史 `auto.index.json` 与 `long_term.md`）。
    #[tracing::instrument(skip(self), fields(otel.name = span_name::MEMORY_LOAD, memory.type = "auto"))]
    async fn load_entries(&self) -> Result<Vec<AutoEntry>, MemoryError> {
        let store_for_read = std::sync::Arc::clone(&self.sqlite);
        let mut entries = tokio::task::spawn_blocking(move || store_for_read.load_auto_memories())
            .await
            .map_err(|e| MemoryError::Io(std::io::Error::other(e.to_string())))?
            .map_err(|e| MemoryError::Io(std::io::Error::other(e.to_string())))?;
        if entries.is_empty() {
            let mut imported: Vec<AutoEntry> = Vec::new();
            if let Some(bytes) = read_legacy_memory_file_safe(&self.index_path).await
                && let Ok(legacy) = serde_json::from_slice::<Vec<AutoEntry>>(&bytes)
            {
                imported.extend(legacy);
            }
            let mut imported_legacy_long_term = false;
            if let Some(bytes) = read_legacy_memory_file_safe(&self.legacy_long_term_path).await
                && let Ok(raw) = String::from_utf8(bytes)
            {
                let trimmed = raw.trim();
                if !trimmed.is_empty() && !imported.iter().any(|e| e.topic == "long-term-legacy") {
                    imported.push(AutoEntry {
                        topic: "long-term-legacy".to_string(),
                        content: trimmed.to_string(),
                        confidence: 0.95,
                        updated: OffsetDateTime::now_utc(),
                        category: AutoCategory::Decision,
                        source: Some(LEGACY_LONG_TERM_FILE.to_string()),
                    });
                    imported_legacy_long_term = true;
                }
            }
            if !imported.is_empty() {
                let to_import = imported.clone();
                let store_for_import = std::sync::Arc::clone(&self.sqlite);
                let persist_ok = tokio::task::spawn_blocking(move || {
                    store_for_import.replace_auto_memories(&to_import)
                })
                .await
                .is_ok_and(|r| r.is_ok());
                if persist_ok && imported_legacy_long_term {
                    let migrated =
                        Utf8PathBuf::from(format!("{}.migrated", self.legacy_long_term_path));
                    let _ = fs::rename(&self.legacy_long_term_path, &migrated).await;
                }
                entries = imported;
            }
        }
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
    /// 代码重构后旧记忆不再误导模型（与仅按时间兜底的 `STALE_AFTER` 互补）。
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

        // 容量淘汰涉及来源文件 `stat`，移入 `spawn_blocking` 避免阻塞 Tokio 异步 worker。
        let entries = tokio::task::spawn_blocking(move || {
            evict_until_fit(&mut entries);
            entries
        })
        .await
        .map_err(|e| MemoryError::Io(std::io::Error::other(e.to_string())))?;

        let count = entries.len();
        self.save_entries_locked(&entries).await?;
        Ok(count)
    }

    /// 清空全部 Auto memory（清空 SQLite `auto_memories` 表并清理历史遗留文件）。
    ///
    /// # Errors
    /// 删除失败时返回 `MemoryError`。
    pub async fn clear(&self) -> Result<(), MemoryError> {
        let _save_guard = self.save_lock.lock().await;
        let store_clone = std::sync::Arc::clone(&self.sqlite);
        tokio::task::spawn_blocking(move || store_clone.clear_auto_memories())
            .await
            .map_err(|e| MemoryError::Io(std::io::Error::other(e.to_string())))?
            .map_err(|e| MemoryError::Io(std::io::Error::other(e.to_string())))?;
        let _ = fs::remove_file(&self.legacy_auto_md_path).await;
        let _ = fs::remove_file(&self.index_path).await;
        let _ = fs::remove_file(&self.legacy_long_term_path).await;
        Ok(())
    }

    /// 加载渲染后的完整 Markdown 正文（供 `minicoding memory read` 与 `@memory` FTS5 检索使用）。
    ///
    /// 空条目返回空串；渲染中涉及的来源文件 `stat` 在 `spawn_blocking` 中执行，不阻塞异步 worker。
    ///
    /// # Errors
    /// `load_entries` 失败时向上传播 `MemoryError`。
    pub async fn load_rendered(&self) -> Result<String, MemoryError> {
        let entries = self.load_entries().await?;
        if entries.is_empty() {
            return Ok(String::new());
        }
        tokio::task::spawn_blocking(move || render_entries(&entries))
            .await
            .map_err(|e| MemoryError::Io(std::io::Error::other(e.to_string())))
    }

    /// 加载极简主题索引指针表（每条一行：`- [category] topic: one-line summary`，供 `AutoMemoryContributor` 默认轻量注入）。
    ///
    /// 空条目返回空串。
    ///
    /// # Errors
    /// `load_entries` 失败时向上传播 `MemoryError`。
    pub async fn load_index(&self) -> Result<String, MemoryError> {
        let entries = self.load_entries().await?;
        Ok(render_index(&entries))
    }

    /// 按 `topic` 精确（忽略大小写）读取单条记忆的完整渲染正文，供 `memory.read` 按需展开。
    ///
    /// # Errors
    /// `load_entries` 失败时向上传播 `MemoryError`。
    pub async fn read_by_topic(&self, topic: &str) -> Result<Option<String>, MemoryError> {
        let wanted = topic.trim().to_string();
        if wanted.is_empty() {
            return Ok(None);
        }
        let entries = self.load_entries().await?;
        let Some(matched) = entries
            .into_iter()
            .find(|e| e.topic.eq_ignore_ascii_case(&wanted))
        else {
            return Ok(None);
        };
        let rendered = tokio::task::spawn_blocking(move || {
            render_single_entry(&matched, OffsetDateTime::now_utc())
        })
        .await
        .map_err(|e| MemoryError::Io(std::io::Error::other(e.to_string())))?;
        Ok(Some(rendered))
    }

    /// 按 SQLite FTS5 BM25 检索匹配记忆全文（供 `memory.read(query=...)` 按需调用）。
    ///
    /// # Errors
    /// `load_entries` 失败时向上传播 `MemoryError`。
    pub async fn search_entries(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<String>, MemoryError> {
        let rendered = self.load_rendered().await?;
        if rendered.trim().is_empty() || query.trim().is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let store = std::sync::Arc::clone(&self.sqlite);
        let q = query.to_string();
        let hits = tokio::task::spawn_blocking(move || {
            let corpus =
                super::retrieval::MemoryRetrieval::from_sqlite_and_markdown(store, &rendered);
            corpus.search(&q, limit)
        })
        .await
        .map_err(|e| MemoryError::Io(std::io::Error::other(e.to_string())))?;
        Ok(hits)
    }

    /// 持久化条目至 SQLite 单一主表（调用方须已持 `save_lock`；零 `auto.md` 磁盘双写）。
    async fn save_entries_locked(&self, entries: &[AutoEntry]) -> Result<(), MemoryError> {
        let store_clone = std::sync::Arc::clone(&self.sqlite);
        let entries_owned = entries.to_vec();
        tokio::task::spawn_blocking(move || store_clone.replace_auto_memories(&entries_owned))
            .await
            .map_err(|e| MemoryError::Io(std::io::Error::other(e.to_string())))?
            .map_err(|e| MemoryError::Io(std::io::Error::other(e.to_string())))?;
        Ok(())
    }
}

/// 渲染极简主题索引指针表（每条一行：`- [category] topic: <单行摘要>`）。
fn render_index(entries: &[AutoEntry]) -> String {
    use std::fmt::Write as _;
    if entries.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    for e in entries {
        let first_line = e
            .content
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("");
        let summary: String = if first_line.chars().count() > INDEX_SUMMARY_MAX_CHARS {
            let mut s: String = first_line.chars().take(INDEX_SUMMARY_MAX_CHARS).collect();
            s.push('…');
            s
        } else {
            first_line.to_string()
        };
        let _ = writeln!(out, "- [{}] {}: {}", e.category.as_str(), e.topic, summary);
    }
    out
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

#[cfg(test)]
#[path = "auto_tests.rs"]
mod tests;
