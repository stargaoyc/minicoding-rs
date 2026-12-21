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
use std::fmt::Write as _;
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

/// 增量刷新并返回工作区全部符号列表（基于 `ignore::WalkBuilder::build_parallel` 多核并行扫盘，仅重新解析新增或 `mtime/len` 发生变化的源码文件）。
#[must_use]
pub fn refresh_workspace_symbols(workdir: &Utf8Path) -> Vec<SymbolEntry> {
    let root = workdir.as_std_path();
    let canonical_key = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());

    let collected: Mutex<BTreeMap<String, (PathBuf, u128, u64)>> = Mutex::new(BTreeMap::new());
    let file_count = std::sync::atomic::AtomicUsize::new(0);
    let walker = WalkBuilder::new(root)
        .hidden(true)
        .git_ignore(true)
        .max_depth(Some(10))
        .build_parallel();

    walker.run(|| {
        let collected = &collected;
        let file_count = &file_count;
        Box::new(move |entry_res| {
            if file_count.load(std::sync::atomic::Ordering::Relaxed) >= MAX_INDEXED_FILES {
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
            let mut guard = collected
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.len() >= MAX_INDEXED_FILES {
                return ignore::WalkState::Quit;
            }
            guard.insert(rel, (path.to_path_buf(), mtime_ns, meta.len()));
            file_count.store(guard.len(), std::sync::atomic::Ordering::Relaxed);
            ignore::WalkState::Continue
        })
    });
    let current_files = collected
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let mut cache = INDEX_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !cache.contains_key(&canonical_key)
        && cache.len() >= MAX_CACHED_WORKDIRS
        && let Some(evict_key) = cache.keys().next().cloned()
    {
        cache.remove(&evict_key);
    }
    let repo = cache.entry(canonical_key).or_default();
    repo.files.retain(|rel, _| current_files.contains_key(rel));

    for (rel, (abs_path, mtime_ns, len)) in current_files {
        let unchanged = repo
            .files
            .get(&rel)
            .is_some_and(|c| c.mtime_ns == mtime_ns && c.len == len);
        if unchanged {
            continue;
        }
        if let Ok(content) = std::fs::read_to_string(&abs_path) {
            let symbols = extract_file_symbols(&rel, &content);
            let mut idents = HashSet::new();
            for m in IDENT_WORD_RE.find_iter(&content) {
                let s = m.as_str();
                if !idents.contains(s) {
                    idents.insert(s.to_string());
                }
            }
            repo.files.insert(
                rel,
                CachedFile {
                    mtime_ns,
                    len,
                    symbols,
                    idents,
                },
            );
        }
    }

    let mut all = Vec::new();
    for file in repo.files.values() {
        all.extend(file.symbols.iter().cloned());
    }
    all
}

/// 按模糊/精确关键词搜索工作区符号定义（精确命中 > 前缀命中 > 子串命中）。
#[must_use]
pub fn search_symbols(workdir: &Utf8Path, query: &str, limit: usize) -> Vec<SymbolEntry> {
    let q = query.trim();
    if q.is_empty() || limit == 0 {
        return Vec::new();
    }
    let q_lower = q.to_ascii_lowercase();
    let all = refresh_workspace_symbols(workdir);
    let mut scored: Vec<(u8, SymbolEntry)> = all
        .into_iter()
        .filter_map(|sym| {
            let name_l = sym.name.to_ascii_lowercase();
            let scoped = sym
                .scope
                .as_ref()
                .map(|s| format!("{s}::{}", sym.name).to_ascii_lowercase());
            let rank = if name_l == q_lower || scoped.as_deref() == Some(q_lower.as_str()) {
                0
            } else if name_l.starts_with(&q_lower) {
                1
            } else if name_l.contains(&q_lower)
                || scoped.as_deref().is_some_and(|s| s.contains(&q_lower))
            {
                2
            } else {
                return None;
            };
            Some((rank, sym))
        })
        .collect();
    scored.sort_by(|(ra, a), (rb, b)| {
        ra.cmp(rb)
            .then_with(|| a.name.len().cmp(&b.name.len()))
            .then_with(|| a.path.cmp(&b.path))
            .then_with(|| a.line.cmp(&b.line))
    });
    scored.into_iter().take(limit).map(|(_, s)| s).collect()
}

/// 查找符号的精确定义位置（支持 `Foo` 或 `Scope::Foo`）。
#[must_use]
pub fn find_definitions(workdir: &Utf8Path, symbol: &str, limit: usize) -> Vec<SymbolEntry> {
    let trimmed = symbol.trim();
    if trimmed.is_empty() || limit == 0 {
        return Vec::new();
    }
    let (wanted_scope, wanted_name) = match trimmed.rsplit_once("::") {
        Some((s, n)) => (Some(s.trim()), n.trim()),
        None => (None, trimmed),
    };
    let all = refresh_workspace_symbols(workdir);
    let mut matches: Vec<SymbolEntry> = all
        .into_iter()
        .filter(|sym| {
            sym.name == wanted_name
                && wanted_scope.is_none_or(|ws| sym.scope.as_deref() == Some(ws))
        })
        .collect();
    matches.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.line.cmp(&b.line)));
    matches.truncate(limit);
    matches
}

/// 跨文件按完整词边界查找符号引用（借助增量缓存中的标识符集合先做内存剪枝，只读命中文件；排除自身定义行，按路径与行号确定性排序）。
#[must_use]
pub fn find_references(workdir: &Utf8Path, symbol: &str, limit: usize) -> Vec<SymbolReference> {
    let name = symbol.trim().rsplit("::").next().unwrap_or("").trim();
    if name.is_empty() || limit == 0 {
        return Vec::new();
    }
    let Ok(word_re) = Regex::new(&format!(r"\b{}\b", regex::escape(name))) else {
        return Vec::new();
    };
    let defs = find_definitions(workdir, symbol, 64);
    let root = workdir.as_std_path();
    let canonical_key = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());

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

fn brace_delta(line: &str) -> i32 {
    let mut delta = 0i32;
    for ch in line.chars() {
        if ch == '{' {
            delta += 1;
        } else if ch == '}' {
            delta -= 1;
        }
    }
    delta
}

fn clip_line(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let prefix: String = s.chars().take(max_chars).collect();
    format!("{prefix}…")
}

/// 读取定义点周围的紧凑代码上下文（定义行及其后 4 行），助力模型一步完成符号跳转。
fn read_definition_snippet(workdir: &Utf8Path, rel_path: &str, line: u32) -> Option<String> {
    let abs = workdir.join(rel_path);
    let text = std::fs::read_to_string(abs.as_std_path()).ok()?;
    let start = line.saturating_sub(1) as usize;
    let lines: Vec<&str> = text.lines().skip(start).take(5).collect();
    if lines.is_empty() {
        return None;
    }
    let mut out = String::new();
    for (i, l) in lines.iter().enumerate() {
        let _ = writeln!(out, "  {:>4} | {l}", start + i + 1);
    }
    Some(out)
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

fn render_outline(resolved: &Utf8Path, rel: &str, limit: usize) -> Result<String, ToolError> {
    let meta = std::fs::metadata(resolved.as_std_path())?;
    if meta.len() > MAX_INDEX_FILE_BYTES {
        return Err(ToolError::InvalidInput(format!(
            "file `{rel}` exceeds {} KiB outline limit (C-07)",
            MAX_INDEX_FILE_BYTES / 1024
        )));
    }
    let content = std::fs::read_to_string(resolved.as_std_path())?;
    let syms = extract_file_symbols(rel, &content);
    if syms.is_empty() {
        return Ok(format!("(no symbols extracted from {rel})"));
    }
    let mut out = format!("# Outline: {rel} ({} symbols)\n", syms.len());
    for s in syms.into_iter().take(limit) {
        let scope_prefix = s
            .scope
            .as_deref()
            .map_or_else(String::new, |sc| format!("{sc}::"));
        let _ = writeln!(
            out,
            "  L{}:{}  [{}] {}{} — {}",
            s.line, s.column, s.kind, scope_prefix, s.name, s.signature
        );
    }
    Ok(out)
}

fn render_symbol_query(
    workdir: &Utf8Path,
    action: &str,
    query: &str,
    limit: usize,
) -> Result<String, ToolError> {
    match action {
        "search" => {
            let hits = search_symbols(workdir, query, limit);
            if hits.is_empty() {
                return Ok(format!("(no symbols matching `{query}`)"));
            }
            let mut out = format!("# Symbol Search `{query}` ({} matches)\n", hits.len());
            for s in hits {
                let scope_prefix = s
                    .scope
                    .as_deref()
                    .map_or_else(String::new, |sc| format!("{sc}::"));
                let _ = writeln!(
                    out,
                    "{}:{}:{}  [{}] {}{}\n    {}",
                    s.path, s.line, s.column, s.kind, scope_prefix, s.name, s.signature
                );
            }
            Ok(out)
        }
        "definition" => {
            let defs = find_definitions(workdir, query, limit);
            if defs.is_empty() {
                let fuzzy = search_symbols(workdir, query, 5);
                let mut msg = format!("no exact definition found for `{query}`.");
                if !fuzzy.is_empty() {
                    msg.push_str(" Closest symbols: ");
                    let names: Vec<String> = fuzzy
                        .into_iter()
                        .map(|s| format!("{} ({}:{})", s.name, s.path, s.line))
                        .collect();
                    msg.push_str(&names.join(", "));
                }
                return Ok(msg);
            }
            let mut out = format!("# Definitions for `{query}` ({} found)\n", defs.len());
            for d in defs {
                let scope_prefix = d
                    .scope
                    .as_deref()
                    .map_or_else(String::new, |sc| format!("{sc}::"));
                let _ = writeln!(
                    out,
                    "\n{}:{}:{}  [{}] {}{}",
                    d.path, d.line, d.column, d.kind, scope_prefix, d.name
                );
                if let Some(snippet) = read_definition_snippet(workdir, &d.path, d.line) {
                    out.push_str(&snippet);
                }
            }
            Ok(out)
        }
        "references" => {
            let refs = find_references(workdir, query, limit);
            if refs.is_empty() {
                return Ok(format!("(no cross-file references found for `{query}`)"));
            }
            let mut out = format!("# References for `{query}` ({} sites)\n", refs.len());
            for r in refs {
                let _ = writeln!(out, "{}:{}:{}  {}", r.path, r.line, r.column, r.preview);
            }
            Ok(out)
        }
        other => Err(ToolError::InvalidInput(format!(
            "unsupported repo.symbol action `{other}` (expected search|definition|references|outline)"
        ))),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use camino::Utf8PathBuf;

    #[test]
    fn extracts_rust_impl_scopes_definitions_and_references() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
        std::fs::write(
            root.join("engine.rs"),
            "pub struct Router {\n    pub id: u32,\n}\n\nimpl Router {\n    pub async fn dispatch_turn(&self) {}\n}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("main.rs"),
            "fn main() {\n    let r = Router { id: 1 };\n    r.dispatch_turn();\n}\n",
        )
        .unwrap();

        let defs = find_definitions(&root, "Router::dispatch_turn", 10);
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].path, "engine.rs");
        assert_eq!(defs[0].line, 6);
        assert_eq!(defs[0].kind, "method");
        assert_eq!(defs[0].scope.as_deref(), Some("Router"));

        let refs = find_references(&root, "dispatch_turn", 10);
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].path, "main.rs");
        assert_eq!(refs[0].line, 3);

        let search_hits = search_symbols(&root, "dispatch", 10);
        assert!(search_hits.iter().any(|s| s.name == "dispatch_turn"));
    }

    #[test]
    fn extracts_ts_and_python_symbols() {
        let ts = "export class SessionStore {\n  async loadSession(id: string) {\n    return id;\n  }\n}\nexport function createStore() {}\n";
        let syms = extract_file_symbols("store.ts", ts);
        assert!(
            syms.iter()
                .any(|s| s.name == "SessionStore" && s.kind == "class")
        );
        assert!(syms.iter().any(|s| s.name == "loadSession"
            && s.kind == "method"
            && s.scope.as_deref() == Some("SessionStore")));
        assert!(
            syms.iter()
                .any(|s| s.name == "createStore" && s.kind == "function")
        );

        let py = "class Runner:\n    def execute(self):\n        pass\n\ndef top_fn():\n    pass\n";
        let py_syms = extract_file_symbols("run.py", py);
        assert!(py_syms.iter().any(|s| s.name == "execute"
            && s.kind == "method"
            && s.scope.as_deref() == Some("Runner")));
        assert!(
            py_syms
                .iter()
                .any(|s| s.name == "top_fn" && s.kind == "def")
        );
    }
}
