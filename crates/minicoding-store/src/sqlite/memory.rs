//! SQLite 记忆子模块：`memory_fts` 全文检索（含 CJK 逐字切分）与 `auto_memories` 单一真相源（RFC-0010 Wave 2）。

use super::{MemoryHit, SqliteStore, ns_to_ts, sqlite_io_err, ts_to_ns};
use minicoding_core::storage::StorageError;
use rusqlite::params;

impl SqliteStore {
    /// 向 `memory_docs` 与 `memory_fts` 写入/更新单条记忆并失效语料指纹缓存。
    ///
    /// # Errors
    /// 数据库事务写入失败时返回 `StorageError`。
    pub fn upsert_memory_doc(
        &self,
        doc_id: &str,
        category: &str,
        topic: &str,
        content: &str,
    ) -> Result<(), StorageError> {
        let indexed_topic = space_cjk_for_fts(topic);
        let indexed_content = space_cjk_for_fts(content);
        let mut conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = conn.transaction().map_err(sqlite_io_err)?;
        tx.execute(
            "INSERT OR REPLACE INTO memory_docs (doc_id, category, topic, raw_content) \
             VALUES (?1, ?2, ?3, ?4)",
            params![doc_id, category, topic, content],
        )
        .map_err(sqlite_io_err)?;
        tx.execute("DELETE FROM memory_fts WHERE doc_id = ?1", params![doc_id])
            .map_err(sqlite_io_err)?;
        tx.execute(
            "INSERT INTO memory_fts (doc_id, category, topic, content) VALUES (?1, ?2, ?3, ?4)",
            params![doc_id, category, indexed_topic, indexed_content],
        )
        .map_err(sqlite_io_err)?;
        tx.commit().map_err(sqlite_io_err)?;
        *self
            .memory_corpus_hash
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        Ok(())
    }

    /// 仅当语料指纹变化时单事务替换 `memory_docs` 与 `memory_fts`（未变更直接返回 `Ok(false)`，零 SQLite 写放大）。
    ///
    /// 锁序严格保持 `conn -> memory_corpus_hash`（与 `upsert_memory_doc` / `replace_auto_memories` / `clear_auto_memories` 一致），
    /// 消除并发写入期间用陈旧指纹覆盖 `None` 导致的 FTS5 永久失步竞态。
    ///
    /// # Errors
    /// 数据库事务写入失败时返回 `StorageError`。
    pub fn replace_memory_corpus_if_changed(
        &self,
        fingerprint: [u8; 32],
        docs: &[(String, String, String, String)],
    ) -> Result<bool, StorageError> {
        let mut conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        {
            let hash_guard = self
                .memory_corpus_hash
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *hash_guard == Some(fingerprint) {
                return Ok(false);
            }
        }
        replace_memory_corpus_on_conn(&mut conn, docs)?;
        *self
            .memory_corpus_hash
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(fingerprint);
        Ok(true)
    }

    /// 单事务全量替换 `memory_docs` 与 `memory_fts` 语料（供 `AutoMemory` + `long_term` 同步检索，消除陈旧条目）。
    ///
    /// # Errors
    /// 数据库事务写入失败时返回 `StorageError`。
    pub fn replace_memory_corpus(
        &self,
        docs: &[(String, String, String, String)],
    ) -> Result<(), StorageError> {
        let mut conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        replace_memory_corpus_on_conn(&mut conn, docs)?;
        *self
            .memory_corpus_hash
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        Ok(())
    }

    /// 使用 SQLite FTS5 `MATCH` 与 `bm25()` 检索记忆条目（返回无损原文并按分数升序 + `doc_id` 稳定排序）。
    ///
    /// # Errors
    /// 查询执行失败时返回 `StorageError`。
    pub fn search_memory(&self, query: &str, limit: usize) -> Result<Vec<MemoryHit>, StorageError> {
        let trimmed = query.trim();
        if trimmed.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let fts_query = sanitize_fts_query(trimmed);
        if fts_query.is_empty() {
            return Ok(Vec::new());
        }
        let lim = i64::try_from(limit).unwrap_or(i64::MAX);
        let rconn = self.read_conn();
        let conn = rconn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = conn
            .prepare(
                "SELECT f.doc_id, COALESCE(d.category, f.category), COALESCE(d.topic, f.topic), \
                        COALESCE(d.raw_content, f.content), bm25(memory_fts) AS score \
                 FROM memory_fts f \
                 LEFT JOIN memory_docs d ON d.doc_id = f.doc_id \
                 WHERE memory_fts MATCH ?1 \
                 ORDER BY score ASC, f.doc_id ASC LIMIT ?2",
            )
            .map_err(sqlite_io_err)?;
        let rows = stmt
            .query_map(params![fts_query, lim], |row| {
                Ok(MemoryHit {
                    doc_id: row.get(0)?,
                    category: row.get(1)?,
                    topic: row.get(2)?,
                    content: row.get(3)?,
                    score: row.get(4)?,
                })
            })
            .map_err(sqlite_io_err)?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item.map_err(sqlite_io_err)?);
        }
        Ok(out)
    }

    /// 从 `state.db::auto_memories` 加载全部自动记忆条目（按更新时间升序，单一真相源）。
    ///
    /// # Errors
    /// SQLite 查询失败时返回 `StorageError`。
    pub fn load_auto_memories(&self) -> Result<Vec<crate::memory::auto::AutoEntry>, StorageError> {
        let rconn = self.read_conn();
        let conn = rconn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = conn
            .prepare(
                "SELECT topic, category, content, confidence, updated_ns, source \
                 FROM auto_memories ORDER BY updated_ns ASC, topic ASC",
            )
            .map_err(sqlite_io_err)?;
        let rows = stmt
            .query_map([], |row| {
                let topic: String = row.get(0)?;
                let category_raw: String = row.get(1)?;
                let content: String = row.get(2)?;
                let confidence: f64 = row.get(3)?;
                let updated_ns: i64 = row.get(4)?;
                let source: Option<String> = row.get(5)?;
                Ok(crate::memory::auto::AutoEntry {
                    topic,
                    content,
                    confidence,
                    updated: ns_to_ts(updated_ns),
                    category: crate::memory::auto::AutoCategory::from_str_lossy(&category_raw),
                    source,
                })
            })
            .map_err(sqlite_io_err)?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item.map_err(sqlite_io_err)?);
        }
        Ok(out)
    }

    /// 单事务替换 `state.db::auto_memories` 全部条目（`AutoMemory` 淘汰/更新后的原子持久化）。
    ///
    /// # Errors
    /// SQLite 事务写入失败时返回 `StorageError`。
    pub fn replace_auto_memories(
        &self,
        entries: &[crate::memory::auto::AutoEntry],
    ) -> Result<(), StorageError> {
        let mut conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = conn.transaction().map_err(sqlite_io_err)?;
        tx.execute("DELETE FROM auto_memories", [])
            .map_err(sqlite_io_err)?;
        for e in entries {
            tx.execute(
                "INSERT INTO auto_memories (topic, category, content, confidence, updated_ns, source) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    e.topic,
                    e.category.as_str(),
                    e.content,
                    e.confidence,
                    ts_to_ns(e.updated),
                    e.source,
                ],
            )
            .map_err(sqlite_io_err)?;
        }
        tx.commit().map_err(sqlite_io_err)?;
        *self
            .memory_corpus_hash
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        Ok(())
    }

    /// 清空 `state.db::auto_memories` 并原子同步清空 `memory_docs` / `memory_fts`（杜绝陈旧 FTS5 残留）。
    ///
    /// # Errors
    /// SQLite 写入失败时返回 `StorageError`。
    pub fn clear_auto_memories(&self) -> Result<(), StorageError> {
        let mut conn = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = conn.transaction().map_err(sqlite_io_err)?;
        tx.execute("DELETE FROM auto_memories", [])
            .map_err(sqlite_io_err)?;
        tx.execute("DELETE FROM memory_docs", [])
            .map_err(sqlite_io_err)?;
        tx.execute("DELETE FROM memory_fts", [])
            .map_err(sqlite_io_err)?;
        tx.commit().map_err(sqlite_io_err)?;
        *self
            .memory_corpus_hash
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        Ok(())
    }
}

/// 在已持锁的 SQLite 连接上执行单事务语料全量替换。
fn replace_memory_corpus_on_conn(
    conn: &mut rusqlite::Connection,
    docs: &[(String, String, String, String)],
) -> Result<(), StorageError> {
    let tx = conn.transaction().map_err(sqlite_io_err)?;
    tx.execute("DELETE FROM memory_docs", [])
        .map_err(sqlite_io_err)?;
    tx.execute("DELETE FROM memory_fts", [])
        .map_err(sqlite_io_err)?;
    for (doc_id, category, topic, raw_content) in docs {
        let indexed_topic = space_cjk_for_fts(topic);
        let indexed_content = space_cjk_for_fts(raw_content);
        tx.execute(
            "INSERT INTO memory_docs (doc_id, category, topic, raw_content) \
             VALUES (?1, ?2, ?3, ?4)",
            params![doc_id, category, topic, raw_content],
        )
        .map_err(sqlite_io_err)?;
        tx.execute(
            "INSERT INTO memory_fts (doc_id, category, topic, content) VALUES (?1, ?2, ?3, ?4)",
            params![doc_id, category, indexed_topic, indexed_content],
        )
        .map_err(sqlite_io_err)?;
    }
    tx.commit().map_err(sqlite_io_err)?;
    Ok(())
}

/// 将任意用户输入安全转为 FTS5 词项查询（防特殊符号语法错误，并对 CJK 逐字拆分避免整句漏检）。
fn sanitize_fts_query(raw: &str) -> String {
    let mut terms: Vec<String> = Vec::new();
    let mut ascii_word = String::new();
    for ch in raw.chars() {
        if is_cjk_char(ch) {
            if !ascii_word.is_empty() {
                terms.push(format!("\"{ascii_word}\""));
                ascii_word.clear();
            }
            terms.push(format!("\"{ch}\""));
        } else if ch.is_alphanumeric() || ch == '_' {
            ascii_word.push(ch);
        } else if !ascii_word.is_empty() {
            terms.push(format!("\"{ascii_word}\""));
            ascii_word.clear();
        }
    }
    if !ascii_word.is_empty() {
        terms.push(format!("\"{ascii_word}\""));
    }
    terms.join(" OR ")
}

/// 在 CJK 字符两侧补空格以便 FTS5 `unicode61` 逐字建索引，同时保留英文/数字词完整。
fn space_cjk_for_fts(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + text.len() / 2);
    for ch in text.chars() {
        if is_cjk_char(ch) {
            if !out.is_empty() && !out.ends_with(' ') {
                out.push(' ');
            }
            out.push(ch);
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{4E00}'..='\u{9FFF}'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{3040}'..='\u{30FF}'
            | '\u{AC00}'..='\u{D7AF}'
    )
}
