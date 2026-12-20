//! `@memory` 记忆检索聚合：基于 SQLite FTS5 (`memory_fts` + `bm25()`) 的统一全文检索（RFC-0006 Track 2）。
//!
//! 取代原手写内存 BM25（`vector.rs` 已删除）：
//! - 启用 `sqlite` feature 时，直接将 `long_term.md` 与 `AutoMemory` 分节同步至 SQLite FTS5
//!   （持久化 `state.db` 或内存 SQLite FTS5 实例），复用内核级 `bm25()` 排序与 CJK 逐字索引；
//! - 无 `sqlite` feature 的极简构建下退化为轻量字面匹配兜底，保持 `--no-default-features` 零告警编译。

use crate::AutoMemory;
use std::collections::BTreeMap;

/// 记忆检索器（SQLite FTS5 单一真相源，取代手写 BM25）。
pub struct MemoryRetrieval {
    /// 稳定有序的 `title -> 整节原文` 映射（同标题时 `auto` 覆盖 `long_term`）。
    docs: BTreeMap<String, String>,
    /// SQLite FTS5 检索引擎（持久化 `state.db` 或内存 SQLite 实例）。
    #[cfg(feature = "sqlite")]
    sqlite: Option<std::sync::Arc<crate::SqliteStore>>,
}

impl Default for MemoryRetrieval {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryRetrieval {
    /// 创建空检索器。
    #[must_use]
    pub fn new() -> Self {
        Self {
            docs: BTreeMap::new(),
            #[cfg(feature = "sqlite")]
            sqlite: None,
        }
    }

    /// 从两份 Markdown 正文构建检索器（启用 `sqlite` 时自动建内存 SQLite FTS5 索引）。
    ///
    /// 两份语料均按 `## ` 标题分节；首节前的游离文本作为无标题文档入索引。
    /// 同标题文档以 `auto` 覆盖 `long_term`（更新鲜）。
    #[must_use]
    pub fn from_markdown(long_term_md: &str, auto_md: &str) -> Self {
        #[cfg(feature = "sqlite")]
        {
            let store = crate::SqliteStore::in_memory()
                .ok()
                .map(std::sync::Arc::new);
            Self::build_with_optional_sqlite(store, long_term_md, auto_md)
        }
        #[cfg(not(feature = "sqlite"))]
        {
            let docs = collect_sections(long_term_md, auto_md);
            Self { docs }
        }
    }

    /// 使用持久化 [`crate::SqliteStore`]（`state.db`）的 `memory_fts` 同步并构建检索器。
    #[cfg(feature = "sqlite")]
    #[must_use]
    pub fn from_sqlite_and_markdown(
        store: std::sync::Arc<crate::SqliteStore>,
        long_term_md: &str,
        auto_md: &str,
    ) -> Self {
        Self::build_with_optional_sqlite(Some(store), long_term_md, auto_md)
    }

    #[cfg(feature = "sqlite")]
    fn build_with_optional_sqlite(
        sqlite: Option<std::sync::Arc<crate::SqliteStore>>,
        long_term_md: &str,
        auto_md: &str,
    ) -> Self {
        use sha2::{Digest, Sha256};

        let docs = collect_sections(long_term_md, auto_md);
        if let Some(ref store) = sqlite {
            let mut hasher = Sha256::new();
            hasher.update(long_term_md.as_bytes());
            hasher.update([0u8]);
            hasher.update(auto_md.as_bytes());
            let fingerprint: [u8; 32] = hasher.finalize().into();

            let rows: Vec<(String, String, String, String)> = docs
                .iter()
                .map(|(title, text)| {
                    let category = if title.starts_with('[') {
                        "auto".to_string()
                    } else {
                        "long_term".to_string()
                    };
                    (title.clone(), category, title.clone(), text.clone())
                })
                .collect();
            if let Err(e) = store.replace_memory_corpus_if_changed(fingerprint, &rows) {
                tracing::warn!(error = %e, "failed to sync memory corpus into SQLite FTS5");
            }
        }
        Self { docs, sqlite }
    }

    /// 从存储构建检索器（async：`AutoMemory` 走 mtime 缓存加载）。
    pub async fn from_stores(auto: &AutoMemory, long_term_md: &str) -> Self {
        let auto_md = auto.load_rendered().await.unwrap_or_else(|e| {
            tracing::warn!(error = %e, "检索语料加载 auto memory 失败，退化为仅 long_term");
            String::new()
        });
        Self::from_markdown(long_term_md, &auto_md)
    }

    /// FTS5 检索 top-k，返回整节文本（标题 + 正文）。
    #[must_use]
    pub fn search(&self, query: &str, k: usize) -> Vec<String> {
        if self.docs.is_empty() || query.trim().is_empty() || k == 0 {
            return Vec::new();
        }
        #[cfg(feature = "sqlite")]
        if let Some(ref store) = self.sqlite {
            match store.search_memory(query, k) {
                Ok(hits) => {
                    return hits
                        .into_iter()
                        .filter_map(|hit| self.docs.get(&hit.doc_id).cloned().or(Some(hit.content)))
                        .collect();
                }
                Err(e) => {
                    tracing::warn!(error = %e, "SQLite FTS5 memory search failed");
                }
            }
        }
        // 无 sqlite feature 时的轻量字面兜底（不含手写 BM25 算法）
        let q_lower = query.to_ascii_lowercase();
        let terms: Vec<&str> = q_lower.split_whitespace().collect();
        let mut matched: Vec<(usize, &String)> = self
            .docs
            .values()
            .filter_map(|text| {
                let lower = text.to_ascii_lowercase();
                let score = terms.iter().filter(|t| lower.contains(**t)).count();
                (score > 0).then_some((score, text))
            })
            .collect();
        matched.sort_by_key(|a| std::cmp::Reverse(a.0));
        matched
            .into_iter()
            .take(k)
            .map(|(_, t)| t.clone())
            .collect()
    }

    /// 语料文档数。
    #[must_use]
    pub fn len(&self) -> usize {
        self.docs.len()
    }

    /// 语料是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.docs.is_empty()
    }
}

fn collect_sections(long_term_md: &str, auto_md: &str) -> BTreeMap<String, String> {
    let mut docs = BTreeMap::new();
    for (source, content) in [("long_term", long_term_md), ("auto", auto_md)] {
        for section in split_sections(content) {
            let title = section.title.unwrap_or_else(|| format!("{source}_intro"));
            let text = match &section.heading_line {
                Some(h) => format!("{h}\n{}", section.body),
                None => section.body.clone(),
            };
            if docs.contains_key(&title) {
                tracing::debug!(
                    title = %title,
                    source,
                    "检索语料同标题覆盖（auto 优先于 long_term）"
                );
            }
            docs.insert(title, text);
        }
    }
    docs
}

/// 分节解析中间结构。
struct RawSection {
    title: Option<String>,
    heading_line: Option<String>,
    body: String,
}

/// 按 `## ` 行切分 Markdown 为节序列。
fn split_sections(content: &str) -> Vec<RawSection> {
    let mut sections: Vec<RawSection> = Vec::new();
    let mut current = RawSection {
        title: None,
        heading_line: None,
        body: String::new(),
    };

    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("## ") {
            if !current.body.trim().is_empty() || current.title.is_some() {
                sections.push(current);
            }
            current = RawSection {
                title: Some(rest.trim().to_string()),
                heading_line: Some(line.to_string()),
                body: String::new(),
            };
        } else {
            current.body.push_str(line);
            current.body.push('\n');
        }
    }
    if !current.body.trim().is_empty() || current.title.is_some() {
        sections.push(current);
    }
    sections
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AutoCategory;
    use camino::Utf8PathBuf;

    fn make(dir: &std::path::Path) -> AutoMemory {
        AutoMemory::with_dir(
            &Utf8PathBuf::from_path_buf(dir.to_owned()).expect("tempdir path is UTF-8"),
        )
    }

    #[test]
    fn chinese_query_ranks_relevant_doc_first() {
        let lt = "## 异步编程规范\n\
                  tokio 运行时不混用 async-std，锁用 tokio Mutex。\n\n\
                  ## 提交规范\n\
                  提交信息使用 Conventional Commits 中文描述。\n";
        let r = MemoryRetrieval::from_markdown(lt, "");
        assert_eq!(r.len(), 2);

        let hits = r.search("并发锁的写法", 1);
        assert_eq!(hits.len(), 1);
        assert!(
            hits[0].contains("异步编程规范"),
            "应命中异步节: {}",
            hits[0]
        );
        assert!(!hits[0].contains("Conventional"));
    }

    #[test]
    fn auto_and_long_term_merged_with_auto_priority() {
        let lt = "## style\nold content from long term\n";
        let auto = "## [pref] style\nupdated via auto memory\n";
        let r = MemoryRetrieval::from_markdown(lt, auto);
        assert_eq!(r.len(), 2, "不同 id 各自成篇");

        let hits = r.search("style updated", 2);
        assert!(hits.iter().any(|h| h.contains("updated via auto memory")));
    }

    #[tokio::test]
    async fn from_stores_includes_auto_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let mem = make(tmp.path());
        mem.add_entry(
            "rust-msrv".to_string(),
            "项目 MSRV 是 199，edition 2024".to_string(),
            AutoCategory::Decision,
            0.9,
        )
        .await
        .expect("add_entry 应成功");

        let r = MemoryRetrieval::from_stores(&mem, "").await;
        assert!(!r.is_empty());
        let hits = r.search("MSRV 版本要求", 3);
        assert!(!hits.is_empty(), "中文 query 应命中 auto 条目: {hits:?}");

        assert!(
            hits[0].contains("[decision] rust-msrv"),
            "返回整节含标题: {}",
            hits[0]
        );
    }

    #[test]
    fn empty_corpus_search_returns_empty() {
        let r = MemoryRetrieval::new();
        assert!(r.is_empty());
        assert!(r.search("anything", 5).is_empty(), "expected empty: search");
    }

    #[test]
    fn intro_text_before_first_heading_is_indexed() {
        let lt = "全局约定：所有代码走 cargo fmt。\n\n## 其他\n正文\n";
        let r = MemoryRetrieval::from_markdown(lt, "");
        assert_eq!(r.len(), 2, "游离导语文档 + 标题节");
        let hits = r.search("cargo fmt 格式化", 1);
        assert!(!hits.is_empty(), "expected non-empty: hits");
        assert!(hits[0].contains("全局约定"));
    }
}
