//! 增量大仓库代码符号索引与跨文件跳转引擎（`repo.map` 后端 + LSP 零依赖回退）。
//!
//! 解决大仓库下“未安装外部语言服务器 / 冷启动慢 / `fs.grep` 无法区分定义与引用”的痛点：
//! - 纯 Rust、零 C 编译器 / `tree-sitter` 依赖，复用 `ignore` + `regex` 扫描最多 2,000 个受 `.gitignore` 约束的源码文件；
//! - 按 `(path, mtime, len)` 做工作区级增量缓存，二次查询大仓库符号耗时 `< 5ms`；
//! - 支持 Rust / TypeScript / JavaScript / Python / Go，记录精确 1-based `line:column`、作用域（如 `impl Runtime` / `class Foo`）与声明签名；
//! - 作为 `repo.map`（`action=search|definition|references|outline`）及 `lsp.definition`/`lsp.references`/`lsp.symbols` 在外部 LSP 不可用时的无缝回退引擎。

use camino::Utf8Path;
use ignore::WalkBuilder;
use minicoding_core::model::{ToolError, ToolResult};
use minicoding_core::tool::ToolContext;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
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
    /// 提取出的符号定义切片（`Arc` 共享只读快照，消除 `repo.map` 锁内深拷贝）。
    symbols: Arc<[SymbolEntry]>,
    /// 该文件内出现的标识符集合（`Arc` 共享只读快照，供 `find_references` O(1) 剪枝与 `repo.map` 零深拷贝构图）。
    idents: Arc<HashSet<String>>,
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
    // 使用有界读取关闭“扫描元数据 vs 解析读取”之间的 TOCTOU OOM 窗口（C-07）。
    let raw = minicoding_core::util::read_file_bounded_utf8(
        abs_path,
        usize::try_from(MAX_INDEX_FILE_BYTES).unwrap_or(512 * 1024),
    )
    .ok()?;
    let sensitive = crate::fs::is_sensitive_path(Utf8Path::new(&rel))
        || abs_path
            .to_str()
            .is_some_and(|p| crate::fs::is_sensitive_path(Utf8Path::new(p)));
    let content = if sensitive {
        minicoding_core::policy::redact(&raw)
    } else {
        raw
    };
    let symbols: Arc<[SymbolEntry]> = extract_file_symbols(&rel, &content).into();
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
            idents: Arc::new(idents),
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

/// `repo.map` 使用的单文件增量符号快照（`Arc` 共享符号切片与标识符集，锁内零深拷贝）。
pub(crate) type RepoMapSnapshotEntry = (String, Arc<[SymbolEntry]>, Arc<HashSet<String>>);

/// 为 `repo.map` 提供共享增量符号索引快照（复核 `(path, mtime, len)` 并行缓存，锁内仅递增 `Arc` 引用计数）。
///
/// 优先纳入 `focus_files`，避免大型仓库超过 `max_files` 上限时按字典序截断掉用户关注的后部模块。
#[must_use]
pub(crate) fn snapshot_repo_map_entries(
    workdir: &Utf8Path,
    max_files: usize,
    focus_files: &[String],
) -> Vec<RepoMapSnapshotEntry> {
    let key = ensure_workspace_indexed(workdir);
    let cache = INDEX_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(repo) = cache.get(&key) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(repo.files.len().min(max_files));
    let mut seen: HashSet<&str> = HashSet::new();
    for focus in focus_files {
        if out.len() >= max_files {
            break;
        }
        let norm = focus.trim().trim_start_matches("./");
        if let Some((rel, file)) = repo.files.get_key_value(norm)
            && seen.insert(rel.as_str())
        {
            out.push((
                rel.clone(),
                Arc::clone(&file.symbols),
                Arc::clone(&file.idents),
            ));
        }
    }
    for (rel, file) in &repo.files {
        if out.len() >= max_files {
            break;
        }
        if seen.insert(rel.as_str()) {
            out.push((
                rel.clone(),
                Arc::clone(&file.symbols),
                Arc::clone(&file.idents),
            ));
        }
    }
    out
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
        let Ok(meta) = std::fs::symlink_metadata(abs.as_std_path()) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_INDEX_FILE_BYTES {
            continue;
        }
        let Ok(raw_content) = minicoding_core::util::read_file_strict_bounded_utf8(
            abs.as_std_path(),
            usize::try_from(MAX_INDEX_FILE_BYTES).unwrap_or(512 * 1024),
        ) else {
            continue;
        };
        let sensitive =
            crate::fs::is_sensitive_path(Utf8Path::new(&rel)) || crate::fs::is_sensitive_path(&abs);
        let content = if sensitive {
            minicoding_core::policy::redact(&raw_content)
        } else {
            raw_content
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
    let meta = std::fs::symlink_metadata(path.as_std_path()).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_INDEX_FILE_BYTES {
        return None;
    }
    let content = minicoding_core::util::read_file_strict_bounded_utf8(
        path.as_std_path(),
        usize::try_from(MAX_INDEX_FILE_BYTES).unwrap_or(512 * 1024),
    )
    .ok()?;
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

#[path = "symbol_index_extract.rs"]
mod extract;
pub use extract::extract_file_symbols;
use extract::is_supported_source_ext;

#[derive(Debug, Deserialize)]
struct RepoSymbolInput {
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

/// 执行统一 `repo.map` 工具的符号导航子动作（`search` / `definition` / `references` / `outline`）。
///
/// 由 `RepoMapTool::execute` 委托调用，与 `PageRank` 骨架图共享同一份 `INDEX_CACHE`，避免双工具重叠。
///
/// # Errors
/// 缺少必需参数、路径越界、任务被取消或后台索引失败时返回 `ToolError`。
pub(crate) async fn execute_symbol_action(
    action: &str,
    params: Value,
    ctx: &ToolContext,
) -> Result<ToolResult, ToolError> {
    let workdir = ctx.workdir.clone();
    let canceller = ctx.canceller.clone();
    let input: RepoSymbolInput = serde_json::from_value(params)
        .map_err(|e| ToolError::InvalidInput(format!("invalid repo.map symbol input: {e}")))?;
    let limit = input.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let action = action.trim().to_ascii_lowercase();

    if action == "outline" {
        let raw_path = input
            .path
            .as_deref()
            .ok_or_else(|| ToolError::InvalidInput("`outline` requires `path`".to_string()))?;
        let resolved = crate::util::resolve_path(&workdir, raw_path)?;
        let rel = raw_path.replace('\\', "/");
        let rendered = tokio::select! {
            () = canceller.cancelled() => return Err(ToolError::Cancelled),
            res = tokio::task::spawn_blocking(move || render_outline(&resolved, &rel, limit)) => {
                res.map_err(|e| ToolError::Exec(format!("repo.map outline failed: {e}")))??
            }
        };
        let (text, truncated) = crate::util::truncate_output(rendered, ctx.max_output_bytes);
        let bytes = text.len();
        let mut res = ToolResult::ok_text(text);
        res.metadata.truncated = truncated;
        res.metadata.bytes = bytes;
        return Ok(res);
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

    let rendered = tokio::select! {
        () = canceller.cancelled() => return Err(ToolError::Cancelled),
        res = tokio::task::spawn_blocking(move || {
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
        }) => {
            res.map_err(|e| ToolError::Exec(format!("repo.map symbol task failed: {e}")))??
        }
    };

    let (text, truncated) = crate::util::truncate_output(rendered, ctx.max_output_bytes);
    let bytes = text.len();
    let mut res = ToolResult::ok_text(text);
    res.metadata.truncated = truncated;
    res.metadata.bytes = bytes;
    Ok(res)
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
    clip_line, contains_ignore_ascii_case, render_outline, render_symbol_query,
    scoped_matches_lower,
};

#[cfg(test)]
#[path = "symbol_index_tests.rs"]
mod tests;
