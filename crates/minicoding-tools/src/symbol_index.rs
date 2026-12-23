//! 增量大仓库代码符号索引与跨文件跳转闭环（`repo.symbol` + LSP 零依赖回退，RFC-0011）。
//!
//! 解决大仓库下“未安装外部语言服务器 / 冷启动慢 / `fs.grep` 无法区分定义与引用”的痛点：
//! - 纯 Rust、零 C 编译器 / `tree-sitter` 依赖，复用 `ignore` + `regex` 扫描最多 2,000 个受 `.gitignore` 约束的源码文件；
//! - 按 `(path, mtime, len)` 做工作区级增量缓存，二次查询大仓库符号耗时 `< 5ms`；
//! - 支持 Rust / TypeScript / JavaScript / Python / Go，记录精确 1-based `line:column`、作用域（如 `impl Runtime` / `class Foo`）与声明签名；
//! - 提供 `repo.symbol` 只读工具（`search` / `definition` / `references` / `outline`），并作为 `lsp.definition` / `lsp.references` / `lsp.symbols` 在外部 LSP 不可用时的无缝回退引擎。

use camino::Utf8Path;
use ignore::WalkBuilder;
use minicoding_core::model::{SideEffect, ToolError, ToolResult, ToolSchema};
use minicoding_core::provider::BoxFuture;
use minicoding_core::tool::{Tool, ToolContext};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use std::time::UNIX_EPOCH;

/// 增量符号索引最多扫描文件数（覆盖大型多 crate / monorepo 仓库，C-07 有界）。
const MAX_INDEXED_FILES: usize = 2_000;
/// 单文件最大索引字节数（512 KiB，跳过生成巨型 bundle）。
const MAX_INDEX_FILE_BYTES: u64 = 512 * 1024;
/// 全局最多缓存的工作区索引数（LRU 风格简单淘汰，防多项目服务内存增长）。
const MAX_CACHED_WORKDIRS: usize = 8;
/// 单次搜索/引用默认与最大返回条数。
const DEFAULT_LIMIT: usize = 30;
const MAX_LIMIT: usize = 100;

static RUST_IMPL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\s*impl(?:<[^>]*>)?\s+(?:[A-Za-z_][A-Za-z0-9_:<>]*\s+for\s+)?([A-Za-z_][A-Za-z0-9_]*)",
    )
    .unwrap_or_else(|_| unreachable!())
});
static RUST_SYM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:default\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?(fn|struct|enum|trait|type|const|static|mod|macro_rules!)\s+([A-Za-z_][A-Za-z0-9_]*)")
        .unwrap_or_else(|_| unreachable!())
});
static TS_SYM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:export\s+)?(?:default\s+)?(?:declare\s+)?(?:abstract\s+)?(?:async\s+)?(function|class|interface|type|enum|const|let)\s+([A-Za-z_$][A-Za-z0-9_$]*)")
        .unwrap_or_else(|_| unreachable!())
});
static TS_METHOD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:public\s+|private\s+|protected\s+|static\s+|readonly\s+|async\s+)*([A-Za-z_$][A-Za-z0-9_$]*)\s*\([^;]*\)\s*(?::[^{;]+)?\{")
        .unwrap_or_else(|_| unreachable!())
});
static PY_SYM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\s*)(?:async\s+)?(def|class)\s+([A-Za-z_][A-Za-z0-9_]*)")
        .unwrap_or_else(|_| unreachable!())
});
static GO_SYM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(func)(?:\s*\(([^)]*)\))?\s+([A-Za-z_][A-Za-z0-9_]*)|^(type|const|var)\s+([A-Za-z_][A-Za-z0-9_]*)")
        .unwrap_or_else(|_| unreachable!())
});

/// 单个提取出的代码符号定义。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SymbolEntry {
    pub name: String,
    pub kind: String,
    pub path: String,
    /// 1-based 行号。
    pub line: u32,
    /// 1-based 列号。
    pub column: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    pub signature: String,
}

/// 跨文件引用命中点。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SymbolReference {
    pub path: String,
    /// 1-based 行号。
    pub line: u32,
    /// 1-based 列号。
    pub column: u32,
    pub preview: String,
}

static IDENT_WORD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b[A-Za-z_$][A-Za-z0-9_$]{1,}\b").unwrap_or_else(|_| unreachable!())
});

#[derive(Debug, Clone)]
struct CachedFile {
    mtime_ns: u128,
    len: u64,
    symbols: Vec<SymbolEntry>,
    /// 该文件内出现的标识符集合，用于 `find_references` O(1) 剪枝候选文件，避免大仓库全盘重复扫描。
    idents: HashSet<String>,
}

#[derive(Debug, Default)]
struct CachedRepoIndex {
    files: BTreeMap<String, CachedFile>,
}

static INDEX_CACHE: LazyLock<Mutex<HashMap<PathBuf, CachedRepoIndex>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn parse_cached_file(
    rel: String,
    abs_path: &std::path::Path,
    mtime_ns: u128,
    len: u64,
) -> Option<(String, CachedFile)> {
    let content = std::fs::read_to_string(abs_path).ok()?;
    let symbols = extract_file_symbols(&rel, &content);
    let mut idents = HashSet::new();
    for m in IDENT_WORD_RE.find_iter(&content) {
        let s = m.as_str();
        if !idents.contains(s) {
            idents.insert(s.to_string());
        }
    }
    Some((
        rel,
        CachedFile {
            mtime_ns,
            len,
            symbols,
            idents,
        },
    ))
}

struct BatchFlusher<'a> {
    collected: &'a Mutex<BTreeMap<String, (PathBuf, u128, u64)>>,
    file_count: &'a std::sync::atomic::AtomicUsize,
    batch: Vec<(String, PathBuf, u128, u64)>,
}

impl BatchFlusher<'_> {
    fn flush(&mut self) -> bool {
        if self.batch.is_empty() {
            return false;
        }
        let mut guard = self
            .collected
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut hit_cap = false;
        for (r, p, mt, l) in self.batch.drain(..) {
            if guard.len() >= MAX_INDEXED_FILES {
                hit_cap = true;
                break;
            }
            guard.insert(r, (p, mt, l));
        }
        self.file_count
            .store(guard.len(), std::sync::atomic::Ordering::Relaxed);
        hit_cap
    }
}

impl Drop for BatchFlusher<'_> {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

/// 并行扫盘收集受 `.gitignore` 约束的受支持源码文件元数据。
fn collect_workspace_files(root: &std::path::Path) -> BTreeMap<String, (PathBuf, u128, u64)> {
    let collected: Mutex<BTreeMap<String, (PathBuf, u128, u64)>> = Mutex::new(BTreeMap::new());
    let file_count = std::sync::atomic::AtomicUsize::new(0);
    let walker = WalkBuilder::new(root)
        .hidden(true)
        .git_ignore(true)
        .max_depth(Some(10))
        .build_parallel();

    walker.run(|| {
        let mut flusher = BatchFlusher {
            collected: &collected,
            file_count: &file_count,
            batch: Vec::with_capacity(32),
        };
        Box::new(move |entry_res| {
            if flusher
                .file_count
                .load(std::sync::atomic::Ordering::Relaxed)
                >= MAX_INDEXED_FILES
            {
                let _ = flusher.flush();
                return ignore::WalkState::Quit;
            }
            let Ok(entry) = entry_res else {
                return ignore::WalkState::Continue;
            };
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                return ignore::WalkState::Continue;
            }
            let path = entry.path();
            if !is_supported_source_ext(path) {
                return ignore::WalkState::Continue;
            }
            let Ok(meta) = entry.metadata() else {
                return ignore::WalkState::Continue;
            };
            if meta.len() > MAX_INDEX_FILE_BYTES {
                return ignore::WalkState::Continue;
            }
            let mtime_ns = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            let rel = path
                .strip_prefix(root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/");
            flusher
                .batch
                .push((rel, path.to_path_buf(), mtime_ns, meta.len()));
            if flusher.batch.len() >= 32 && flusher.flush() {
                return ignore::WalkState::Quit;
            }
            ignore::WalkState::Continue
        })
    });
    collected
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// 增量刷新工作区索引缓存并返回规范化缓存键（扫盘与磁盘/正则解析全部在全局锁外并行执行，避免阻塞并发会话）。
fn ensure_workspace_indexed(workdir: &Utf8Path) -> PathBuf {
    let root = workdir.as_std_path();
    let canonical_key = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let current_files = collect_workspace_files(root);

    // 1. 短锁 diff：仅筛选出新增或 mtime/len 变更的文件列表，立即释放全局锁
    let to_parse: Vec<(String, PathBuf, u128, u64)> = {
        let mut cache = INDEX_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !cache.contains_key(&canonical_key)
            && cache.len() >= MAX_CACHED_WORKDIRS
            && let Some(evict_key) = cache.keys().next().cloned()
        {
            cache.remove(&evict_key);
        }
        let repo = cache.entry(canonical_key.clone()).or_default();
        repo.files.retain(|rel, _| current_files.contains_key(rel));
        current_files
            .into_iter()
            .filter(|(rel, (_, mtime_ns, len))| {
                !repo
                    .files
                    .get(rel)
                    .is_some_and(|c| c.mtime_ns == *mtime_ns && c.len == *len)
            })
            .map(|(rel, (abs, mt, len))| (rel, abs, mt, len))
            .collect()
    };

    // 2. 锁外并行解析变更文件（大仓库首次冷索引充分利用多核，零阻塞其他会话）
    let parsed_entries: Vec<(String, CachedFile)> = if to_parse.len() < 8 {
        to_parse
            .into_iter()
            .filter_map(|(rel, abs, mt, len)| parse_cached_file(rel, &abs, mt, len))
            .collect()
    } else {
        let threads = std::thread::available_parallelism()
            .map_or(4, std::num::NonZeroUsize::get)
            .min(8);
        let chunk_size = to_parse.len().div_ceil(threads);
        std::thread::scope(|s| {
            let handles: Vec<_> = to_parse
                .chunks(chunk_size)
                .map(|chunk| {
                    s.spawn(move || {
                        chunk
                            .iter()
                            .filter_map(|(rel, abs, mt, len)| {
                                parse_cached_file(rel.clone(), abs, *mt, *len)
                            })
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            let mut merged = Vec::with_capacity(to_parse.len());
            for h in handles {
                if let Ok(part) = h.join() {
                    merged.extend(part);
                }
            }
            merged
        })
    };

    // 3. 短锁回写增量解析结果
    if !parsed_entries.is_empty() {
        let mut cache = INDEX_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let repo = cache.entry(canonical_key.clone()).or_default();
        for (rel, cached) in parsed_entries {
            repo.files.insert(rel, cached);
        }
    }
    canonical_key
}

/// `repo.map` 使用的单文件增量符号快照：`(rel_path, defs(kind, name), idents)`。
pub(crate) type RepoMapSnapshotEntry = (String, Vec<(String, String)>, HashSet<String>);

/// 为 `repo.map` 提供共享增量符号索引快照（复核 `(path, mtime, len)` 并行缓存，零重复扫盘与正则解析）。
#[must_use]
pub(crate) fn snapshot_repo_map_entries(
    workdir: &Utf8Path,
    max_files: usize,
) -> Vec<RepoMapSnapshotEntry> {
    let key = ensure_workspace_indexed(workdir);
    let cache = INDEX_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(repo) = cache.get(&key) else {
        return Vec::new();
    };
    repo.files
        .iter()
        .take(max_files)
        .map(|(rel, file)| {
            let defs = file
                .symbols
                .iter()
                .map(|s| (s.kind.clone(), s.name.clone()))
                .collect();
            (rel.clone(), defs, file.idents.clone())
        })
        .collect()
}

/// 增量刷新并返回工作区全部符号列表（基于 `ignore::WalkBuilder::build_parallel` 多核并行扫盘，仅重新解析新增或 `mtime/len` 发生变化的源码文件）。
#[must_use]
pub fn refresh_workspace_symbols(workdir: &Utf8Path) -> Vec<SymbolEntry> {
    let key = ensure_workspace_indexed(workdir);
    let cache = INDEX_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut all = Vec::new();
    if let Some(repo) = cache.get(&key) {
        for file in repo.files.values() {
            all.extend(file.symbols.iter().cloned());
        }
    }
    all
}

/// 按已索引工作区缓存键执行符号搜索（锁内零多余堆分配，仅克隆命中项）。
pub(crate) fn search_symbols_in_indexed(
    key: &std::path::Path,
    query: &str,
    limit: usize,
) -> Vec<SymbolEntry> {
    let q = query.trim();
    if q.is_empty() || limit == 0 {
        return Vec::new();
    }
    let q_lower = q.to_ascii_lowercase();
    let mut scored: Vec<(u8, SymbolEntry)> = {
        let cache = INDEX_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.get(key).map_or_default(|repo| {
            repo.files
                .values()
                .flat_map(|f| f.symbols.iter())
                .filter_map(|sym| {
                    let (scoped_exact, scoped_contains) =
                        sym.scope.as_deref().map_or((false, false), |s| {
                            scoped_matches_lower(s, &sym.name, &q_lower)
                        });
                    let rank = if sym.name.eq_ignore_ascii_case(&q_lower) || scoped_exact {
                        0
                    } else if sym.name.len() >= q_lower.len()
                        && sym.name.as_bytes()[..q_lower.len()]
                            .eq_ignore_ascii_case(q_lower.as_bytes())
                    {
                        1
                    } else if contains_ignore_ascii_case(&sym.name, &q_lower) || scoped_contains {
                        2
                    } else {
                        return None;
                    };
                    Some((rank, sym.clone()))
                })
                .collect()
        })
    };
    scored.sort_by(|(ra, a), (rb, b)| {
        ra.cmp(rb)
            .then_with(|| a.name.len().cmp(&b.name.len()))
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.line.cmp(&b.line))
    });
    scored.into_iter().take(limit).map(|(_, s)| s).collect()
}

/// 按模糊/精确关键词搜索工作区符号定义（精确命中 > 前缀命中 > 子串命中；直接锁内零分配筛选，仅克隆命中项）。
#[must_use]
pub fn search_symbols(workdir: &Utf8Path, query: &str, limit: usize) -> Vec<SymbolEntry> {
    if query.trim().is_empty() || limit == 0 {
        return Vec::new();
    }
    let key = ensure_workspace_indexed(workdir);
    search_symbols_in_indexed(&key, query, limit)
}

/// 按已索引工作区缓存键查找符号精确定义（避免调用链重复扫盘）。
pub(crate) fn find_definitions_in_indexed(
    key: &std::path::Path,
    symbol: &str,
    limit: usize,
) -> Vec<SymbolEntry> {
    let trimmed = symbol.trim();
    if trimmed.is_empty() || limit == 0 {
        return Vec::new();
    }
    let (wanted_scope, wanted_name) = match trimmed.rsplit_once("::") {
        Some((s, n)) => (Some(s.trim()), n.trim()),
        None => (None, trimmed),
    };
    let mut matches: Vec<SymbolEntry> = {
        let cache = INDEX_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.get(key).map_or_default(|repo| {
            repo.files
                .values()
                .flat_map(|f| f.symbols.iter())
                .filter(|sym| {
                    sym.name == wanted_name
                        && wanted_scope.is_none_or(|ws| sym.scope.as_deref() == Some(ws))
                })
                .cloned()
                .collect()
        })
    };
    matches.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.line.cmp(&b.line)));
    matches.truncate(limit);
    matches
}

/// 查找符号的精确定义位置（支持 `Foo` 或 `Scope::Foo`；直接锁内筛选，仅克隆命中项）。
#[must_use]
pub fn find_definitions(workdir: &Utf8Path, symbol: &str, limit: usize) -> Vec<SymbolEntry> {
    if symbol.trim().is_empty() || limit == 0 {
        return Vec::new();
    }
    let key = ensure_workspace_indexed(workdir);
    find_definitions_in_indexed(&key, symbol, limit)
}

/// 跨文件按完整词边界查找符号引用（单次索引刷新 + 标识符集合内存剪枝，只读命中文件；排除自身定义行，按路径与行号确定性排序）。
#[must_use]
pub fn find_references(workdir: &Utf8Path, symbol: &str, limit: usize) -> Vec<SymbolReference> {
    let name = symbol.trim().rsplit("::").next().unwrap_or("").trim();
    if name.is_empty() || limit == 0 {
        return Vec::new();
    }
    let Ok(word_re) = Regex::new(&format!(r"\b{}\b", regex::escape(name))) else {
        return Vec::new();
    };
    let canonical_key = ensure_workspace_indexed(workdir);
    let defs = find_definitions_in_indexed(&canonical_key, symbol, 64);

    // 先从已刷新的增量缓存按 `idents.contains(name)` 精确剪枝候选文件列表，避免大仓库全盘读 IO
    let candidate_rels: Vec<String> = {
        let cache = INDEX_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.get(&canonical_key).map_or_default(|repo| {
            repo.files
                .iter()
                .filter(|(_, f)| f.idents.contains(name))
                .map(|(rel, _)| rel.clone())
                .collect()
        })
    };

    let mut refs = Vec::new();
    for rel in candidate_rels {
        if refs.len() >= limit {
            break;
        }
        let abs = workdir.join(&rel);
        let Ok(meta) = std::fs::metadata(abs.as_std_path()) else {
            continue;
        };
        if meta.len() > MAX_INDEX_FILE_BYTES {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(abs.as_std_path()) else {
            continue;
        };
        if !content.contains(name) {
            continue;
        }
        for (idx, line_text) in content.lines().enumerate() {
            if refs.len() >= limit {
                break;
            }
            let Some(m) = word_re.find(line_text) else {
                continue;
            };
            let line_no = u32::try_from(idx + 1).unwrap_or(u32::MAX);
            if defs.iter().any(|d| d.path == rel && d.line == line_no) {
                continue;
            }
            let col_no = u32::try_from(line_text[..m.start()].chars().count() + 1).unwrap_or(1);
            let preview = clip_line(line_text.trim(), 120);
            refs.push(SymbolReference {
                path: rel.clone(),
                line: line_no,
                column: col_no,
                preview,
            });
        }
    }
    refs
}

/// 从指定文件与 1-based `(line, character)` 提取光标处标识符（受 512 KiB C-07 体积上限保护，供 `lsp.*` 零依赖回退调用）。
#[must_use]
pub fn identifier_at_position(path: &Utf8Path, line: u32, character: u32) -> Option<String> {
    let meta = std::fs::metadata(path.as_std_path()).ok()?;
    if meta.len() > MAX_INDEX_FILE_BYTES {
        return None;
    }
    let content = std::fs::read_to_string(path.as_std_path()).ok()?;
    let target_line = content.lines().nth(line.saturating_sub(1) as usize)?;
    let chars: Vec<char> = target_line.chars().collect();
    if chars.is_empty() {
        return None;
    }
    let idx = (character.saturating_sub(1) as usize).min(chars.len().saturating_sub(1));
    let is_ident = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '$';
    let pivot = if is_ident(chars[idx]) {
        idx
    } else if idx > 0 && is_ident(chars[idx - 1]) {
        idx - 1
    } else {
        return None;
    };
    let mut start = pivot;
    while start > 0 && is_ident(chars[start - 1]) {
        start -= 1;
    }
    let mut end = pivot + 1;
    while end < chars.len() && is_ident(chars[end]) {
        end += 1;
    }
    let ident: String = chars[start..end].iter().collect();
    (!ident.is_empty()).then_some(ident)
}

/// 提取单个源码文件的全部符号大纲（用于 `repo.symbol(action="outline")` 与 `lsp.symbols` 回退）。
#[must_use]
pub fn extract_file_symbols(rel_path: &str, content: &str) -> Vec<SymbolEntry> {
    let ext = std::path::Path::new(rel_path)
        .extension()
        .and_then(|e| e.to_str())
        .map_or_default(str::to_ascii_lowercase);
    match ext.as_str() {
        "rs" => extract_rust_symbols(rel_path, content),
        "ts" | "tsx" | "js" | "jsx" | "mts" | "mjs" => extract_ts_symbols(rel_path, content),
        "py" | "pyi" => extract_python_symbols(rel_path, content),
        "go" => extract_go_symbols(rel_path, content),
        _ => Vec::new(),
    }
}

fn is_supported_source_ext(path: &std::path::Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "rs" | "ts" | "tsx" | "js" | "jsx" | "mts" | "mjs" | "py" | "pyi" | "go"
    )
}

fn extract_rust_symbols(rel_path: &str, content: &str) -> Vec<SymbolEntry> {
    let mut out = Vec::new();
    let mut current_impl: Option<String> = None;
    let mut impl_brace_depth: i32 = 0;

    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        let line_no = u32::try_from(idx + 1).unwrap_or(u32::MAX);

        if current_impl.is_none()
            && let Some(cap) = RUST_IMPL_RE.captures(line)
            && let Some(ty) = cap.get(1)
        {
            current_impl = Some(ty.as_str().to_string());
            impl_brace_depth = brace_delta(trimmed);
            continue;
        }

        if let Some(cap) = RUST_SYM_RE.captures(line)
            && let (Some(kind_m), Some(name_m)) = (cap.get(1), cap.get(2))
        {
            let kind = if kind_m.as_str() == "fn" && current_impl.is_some() {
                "method"
            } else {
                kind_m.as_str()
            };
            let col = u32::try_from(line[..name_m.start()].chars().count() + 1).unwrap_or(1);
            out.push(SymbolEntry {
                name: name_m.as_str().to_string(),
                kind: kind.to_string(),
                path: rel_path.to_string(),
                line: line_no,
                column: col,
                scope: if kind == "method" {
                    current_impl.clone()
                } else {
                    None
                },
                signature: clip_line(trimmed, 120),
            });
        }

        if current_impl.is_some() {
            impl_brace_depth += brace_delta(trimmed);
            if impl_brace_depth <= 0 {
                current_impl = None;
                impl_brace_depth = 0;
            }
        }
    }
    out
}

fn extract_ts_symbols(rel_path: &str, content: &str) -> Vec<SymbolEntry> {
    const RESERVED: &[&str] = &[
        "if", "for", "while", "switch", "catch", "return", "function",
    ];
    let mut out = Vec::new();
    let mut current_class: Option<String> = None;
    let mut class_brace_depth: i32 = 0;

    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        let line_no = u32::try_from(idx + 1).unwrap_or(u32::MAX);

        if let Some(cap) = TS_SYM_RE.captures(line)
            && let (Some(kind_m), Some(name_m)) = (cap.get(1), cap.get(2))
        {
            let kind = kind_m.as_str();
            let name = name_m.as_str();
            // 仅收录顶层或 export 的 const/let（避免把函数内局部变量当符号索引）
            let is_top_or_export =
                !line.starts_with(' ') && !line.starts_with('\t') || trimmed.starts_with("export ");
            if matches!(kind, "const" | "let") && !is_top_or_export {
                // skip local variable
            } else {
                let col = u32::try_from(line[..name_m.start()].chars().count() + 1).unwrap_or(1);
                out.push(SymbolEntry {
                    name: name.to_string(),
                    kind: kind.to_string(),
                    path: rel_path.to_string(),
                    line: line_no,
                    column: col,
                    scope: None,
                    signature: clip_line(trimmed, 120),
                });
                if kind == "class" {
                    current_class = Some(name.to_string());
                    class_brace_depth = brace_delta(trimmed);
                    continue;
                }
            }
        } else if current_class.is_some()
            && let Some(cap) = TS_METHOD_RE.captures(line)
            && let Some(name_m) = cap.get(1)
            && !RESERVED.contains(&name_m.as_str())
        {
            let col = u32::try_from(line[..name_m.start()].chars().count() + 1).unwrap_or(1);
            out.push(SymbolEntry {
                name: name_m.as_str().to_string(),
                kind: "method".to_string(),
                path: rel_path.to_string(),
                line: line_no,
                column: col,
                scope: current_class.clone(),
                signature: clip_line(trimmed, 120),
            });
        }

        if current_class.is_some() {
            class_brace_depth += brace_delta(trimmed);
            if class_brace_depth <= 0 {
                current_class = None;
                class_brace_depth = 0;
            }
        }
    }
    out
}

fn extract_python_symbols(rel_path: &str, content: &str) -> Vec<SymbolEntry> {
    let mut out = Vec::new();
    let mut current_class: Option<(usize, String)> = None;

    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let line_no = u32::try_from(idx + 1).unwrap_or(u32::MAX);
        if let Some(cap) = PY_SYM_RE.captures(line)
            && let (Some(indent_m), Some(kind_m), Some(name_m)) =
                (cap.get(1), cap.get(2), cap.get(3))
        {
            let indent = indent_m.as_str().len();
            if let Some((cls_indent, _)) = &current_class
                && indent <= *cls_indent
            {
                current_class = None;
            }
            let kind = kind_m.as_str();
            let name = name_m.as_str();
            let col = u32::try_from(line[..name_m.start()].chars().count() + 1).unwrap_or(1);
            let scope = if kind == "def" {
                current_class.as_ref().map(|(_, c)| c.clone())
            } else {
                None
            };
            out.push(SymbolEntry {
                name: name.to_string(),
                kind: if scope.is_some() {
                    "method".to_string()
                } else {
                    kind.to_string()
                },
                path: rel_path.to_string(),
                line: line_no,
                column: col,
                scope,
                signature: clip_line(trimmed, 120),
            });
            if kind == "class" {
                current_class = Some((indent, name.to_string()));
            }
        }
    }
    out
}

fn extract_go_symbols(rel_path: &str, content: &str) -> Vec<SymbolEntry> {
    let mut out = Vec::new();
    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        let line_no = u32::try_from(idx + 1).unwrap_or(u32::MAX);
        if let Some(cap) = GO_SYM_RE.captures(line) {
            if let Some(name_m) = cap.get(3) {
                let recv = cap.get(2).map(|m| m.as_str().trim());
                let scope = recv.and_then(|r| {
                    r.split_whitespace()
                        .last()
                        .map(|t| t.trim_start_matches('*').to_string())
                });
                let col = u32::try_from(line[..name_m.start()].chars().count() + 1).unwrap_or(1);
                out.push(SymbolEntry {
                    name: name_m.as_str().to_string(),
                    kind: if scope.is_some() { "method" } else { "func" }.to_string(),
                    path: rel_path.to_string(),
                    line: line_no,
                    column: col,
                    scope,
                    signature: clip_line(trimmed, 120),
                });
            } else if let (Some(kind_m), Some(name_m)) = (cap.get(4), cap.get(5)) {
                let col = u32::try_from(line[..name_m.start()].chars().count() + 1).unwrap_or(1);
                out.push(SymbolEntry {
                    name: name_m.as_str().to_string(),
                    kind: kind_m.as_str().to_string(),
                    path: rel_path.to_string(),
                    line: line_no,
                    column: col,
                    scope: None,
                    signature: clip_line(trimmed, 120),
                });
            }
        }
    }
    out
}

/// 大仓库增量符号检索与跳转只读工具（`repo.symbol`）。
pub struct RepoSymbolTool {
    schema: ToolSchema,
}

impl Default for RepoSymbolTool {
    fn default() -> Self {
        Self::new()
    }
}

impl RepoSymbolTool {
    /// 构造 `repo.symbol` 工具。
    #[must_use]
    pub fn new() -> Self {
        let schema = ToolSchema {
            name: "repo.symbol".to_string(),
            description: "Fast mtime-cached incremental symbol index & jump tool across Rust/TS/JS/Python/Go repositories (works offline without an external LSP server). Supports `search` (fuzzy workspace symbol search), `definition` (jump to exact file:line:col with snippet), `references` (cross-file call/usage sites), and `outline` (file symbol tree).".to_string(),
            input_schema: json!({
                "type": "object",
                "required": ["action"],
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["search", "definition", "references", "outline"],
                        "description": "Operation mode: `search` symbols by query, jump to `definition`, find `references`, or list file `outline`."
                    },
                    "query": {
                        "type": "string",
                        "description": "Symbol name or fuzzy query (required for `search`, `definition`, `references`; supports `Scope::method`)."
                    },
                    "path": {
                        "type": "string",
                        "description": "Workspace-relative file path (required for `outline`, optional for `definition`/`references` with `line`+`character`)."
                    },
                    "line": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional 1-based line number to resolve symbol at cursor when `query` is omitted."
                    },
                    "character": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional 1-based column number to resolve symbol at cursor when `query` is omitted."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 100,
                        "default": DEFAULT_LIMIT,
                        "description": "Maximum number of results to return."
                    }
                }
            }),
        };
        Self { schema }
    }
}

#[derive(Debug, Deserialize)]
struct RepoSymbolInput {
    action: String,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    line: Option<u32>,
    #[serde(default)]
    character: Option<u32>,
    #[serde(default)]
    limit: Option<usize>,
}

impl Tool for RepoSymbolTool {
    fn name(&self) -> &'static str {
        "repo.symbol"
    }

    fn schema(&self) -> &ToolSchema {
        &self.schema
    }

    fn side_effect(&self) -> SideEffect {
        SideEffect::None
    }

    fn execute(
        &self,
        params: Value,
        ctx: &ToolContext,
    ) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
        let workdir = ctx.workdir.clone();
        Box::pin(async move {
            let input: RepoSymbolInput = serde_json::from_value(params)
                .map_err(|e| ToolError::InvalidInput(format!("invalid repo.symbol input: {e}")))?;
            let limit = input.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
            let action = input.action.trim().to_ascii_lowercase();

            if action == "outline" {
                let raw_path = input.path.as_deref().ok_or_else(|| {
                    ToolError::InvalidInput("`outline` requires `path`".to_string())
                })?;
                let resolved = crate::util::resolve_path(&workdir, raw_path)?;
                let rel = raw_path.replace('\\', "/");
                let rendered =
                    tokio::task::spawn_blocking(move || render_outline(&resolved, &rel, limit))
                        .await
                        .map_err(|e| {
                            ToolError::Exec(format!("repo.symbol outline failed: {e}"))
                        })??;
                return Ok(ToolResult::ok_text(rendered));
            }

            let pre_resolved = match (
                input
                    .query
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
                input.path.as_deref(),
                input.line,
                input.character,
            ) {
                (Some(q), _, _, _) => SymbolTarget::Query(q.to_string()),
                (None, Some(raw_path), Some(line), Some(character)) => {
                    let resolved = crate::util::resolve_path(&workdir, raw_path)?;
                    SymbolTarget::Position {
                        resolved,
                        raw_path: raw_path.to_string(),
                        line,
                        character,
                    }
                }
                _ => {
                    return Err(ToolError::InvalidInput(format!(
                        "`{action}` requires `query` (or `path` + `line` + `character`)"
                    )));
                }
            };

            let rendered = tokio::task::spawn_blocking(move || {
                let query = match pre_resolved {
                    SymbolTarget::Query(q) => q,
                    SymbolTarget::Position {
                        resolved,
                        raw_path,
                        line,
                        character,
                    } => identifier_at_position(&resolved, line, character).ok_or_else(|| {
                        ToolError::InvalidInput(format!(
                            "no identifier found at {raw_path}:{line}:{character}"
                        ))
                    })?,
                };
                render_symbol_query(&workdir, &action, &query, limit)
            })
            .await
            .map_err(|e| ToolError::Exec(format!("repo.symbol task failed: {e}")))??;

            Ok(ToolResult::ok_text(rendered))
        })
    }
}

enum SymbolTarget {
    Query(String),
    Position {
        resolved: camino::Utf8PathBuf,
        raw_path: String,
        line: u32,
        character: u32,
    },
}

#[path = "symbol_index_render.rs"]
mod render;
use render::{
    brace_delta, clip_line, contains_ignore_ascii_case, render_outline, render_symbol_query,
    scoped_matches_lower,
};

#[cfg(test)]
#[path = "symbol_index_tests.rs"]
mod tests;
