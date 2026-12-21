//! 纯 Rust 增量代码骨架图工具（`repo.map`，RFC-0003 Stage 5）。
//!
//! 借鉴 Aider Repo Map 的符号图 + Personalized `PageRank` 思路，但完全基于已有纯 Rust 依赖
//! （`ignore` + `regex`），零 C 编译器 / `tree-sitter` 依赖：
//! - 扫描工作区受 gitignore 约束的源码文件（Rust / TypeScript / JavaScript / Python / Go）；
//! - 提取顶层函数/结构体/枚举/Trait/类/接口定义与跨文件标识符引用边；
//! - 执行 15 轮 Personalized PageRank（支持 `focus_files` 加权偏置），按核心度排序；
//! - 在 `token_budget`（默认 1500 tokens ≈ 6000 字符）内输出紧凑代码骨架，帮助模型冷启动快速定位。

use camino::Utf8Path;
use ignore::WalkBuilder;
use minicoding_core::model::{SideEffect, ToolError, ToolResult, ToolSchema};
use minicoding_core::provider::BoxFuture;
use minicoding_core::tool::{Tool, ToolContext, ToolRegistry};
use regex::Regex;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::{Arc, LazyLock};

/// 默认输出 token 预算（按 ~4 字符/token 换算）。
const DEFAULT_TOKEN_BUDGET: usize = 1500;
/// 最多扫描文件数（防超大 monorepo 拖慢工具调用，C-07）。
const MAX_SCANNED_FILES: usize = 400;
/// 单文件最大扫描字节数（256 KiB）。
const MAX_FILE_BYTES: u64 = 256 * 1024;
/// `PageRank` 阻尼系数。
const PAGERANK_DAMPING: f64 = 0.85;
/// `PageRank` 幂迭代轮次。
const PAGERANK_ITERS: usize = 15;

static RUST_DEF_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?(fn|struct|enum|trait|type|const|mod)\s+([A-Za-z_][A-Za-z0-9_]*)")
        .unwrap_or_else(|_| unreachable!())
});
static TS_DEF_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^\s*(?:export\s+)?(?:default\s+)?(?:async\s+)?(function|class|interface|type|enum)\s+([A-Za-z_][A-Za-z0-9_]*)")
        .unwrap_or_else(|_| unreachable!())
});
static PY_DEF_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^(?:async\s+)?(def|class)\s+([A-Za-z_][A-Za-z0-9_]*)")
        .unwrap_or_else(|_| unreachable!())
});
static GO_DEF_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)^(func(?:\s*\([^)]*\))?|type)\s+([A-Za-z_][A-Za-z0-9_]*)")
        .unwrap_or_else(|_| unreachable!())
});
static IDENT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b[A-Za-z_][A-Za-z0-9_]{2,}\b").unwrap_or_else(|_| unreachable!())
});

#[derive(Debug, Clone)]
struct FileEntry {
    rel_path: String,
    defs: Vec<(String, String)>, // (kind, symbol_name)
    idents: HashSet<String>,
}

/// 纯 Rust 代码骨架图只读工具（`repo.map`）。
pub struct RepoMapTool {
    schema: ToolSchema,
}

impl Default for RepoMapTool {
    fn default() -> Self {
        Self::new()
    }
}

impl RepoMapTool {
    /// 构造 `repo.map` 工具。
    #[must_use]
    pub fn new() -> Self {
        let schema = ToolSchema {
            name: "repo.map".to_string(),
            description: "Generate a PageRank-ranked repository symbol skeleton map (Rust/TS/JS/Python/Go) within a compact token budget. Optionally pass focus_files to bias ranking toward related modules.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "token_budget": {
                        "type": "integer",
                        "minimum": 200,
                        "maximum": 8000,
                        "default": DEFAULT_TOKEN_BUDGET,
                        "description": "Approximate token budget for the rendered repository map"
                    },
                    "focus_files": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional workspace-relative paths to personalize PageRank bias"
                    }
                }
            }),
        };
        Self { schema }
    }
}

impl Tool for RepoMapTool {
    fn name(&self) -> &'static str {
        "repo.map"
    }
    fn schema(&self) -> &ToolSchema {
        &self.schema
    }
    fn side_effect(&self) -> SideEffect {
        SideEffect::None
    }
    fn execute(
        &self,
        input: Value,
        ctx: &ToolContext,
    ) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
        let workdir = ctx.workdir.clone();
        Box::pin(async move {
            let token_budget = input
                .get("token_budget")
                .and_then(Value::as_u64)
                .and_then(|v| usize::try_from(v).ok())
                .map_or(DEFAULT_TOKEN_BUDGET, |v| v.clamp(200, 8000));
            let focus_files: Vec<String> = input
                .get("focus_files")
                .and_then(Value::as_array)
                .map_or_default(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(|s| s.replace('\\', "/"))
                        .collect()
                });

            let map_text = tokio::task::spawn_blocking(move || {
                build_repo_map(&workdir, token_budget, &focus_files)
            })
            .await
            .map_err(|e| ToolError::Exec(format!("repo.map task failed: {e}")))?;

            Ok(ToolResult::ok_text(map_text))
        })
    }
}

/// 扫描工作区、计算 Personalized `PageRank` 并按预算渲染代码骨架图。
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn build_repo_map(workdir: &Utf8Path, token_budget: usize, focus_files: &[String]) -> String {
    let entries = collect_source_entries(workdir);
    if entries.is_empty() {
        return "(no supported source files found in workspace)".to_string();
    }

    // 符号名 -> 定义该符号的文件索引列表
    let mut symbol_definers: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, entry) in entries.iter().enumerate() {
        for (_, sym) in &entry.defs {
            symbol_definers.entry(sym.clone()).or_default().push(idx);
        }
    }

    // 构建有向引用图：若文件 i 引用了文件 j 定义的符号，则添加边 i -> j
    let n = entries.len();
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (src, entry) in entries.iter().enumerate() {
        let mut targets: HashSet<usize> = HashSet::new();
        for ident in &entry.idents {
            if let Some(definers) = symbol_definers.get(ident) {
                for &dst in definers {
                    if dst != src {
                        targets.insert(dst);
                    }
                }
            }
        }
        adj[src] = targets.into_iter().collect();
    }

    // Personalized PageRank 偏置向量（focus_files 权重放大 5x）
    let focus_set: HashSet<&str> = focus_files.iter().map(String::as_str).collect();
    let mut personal = vec![1.0_f64; n];
    for (i, entry) in entries.iter().enumerate() {
        if focus_set.contains(entry.rel_path.as_str()) {
            personal[i] = 5.0;
        }
    }
    let p_sum: f64 = personal.iter().sum();
    for p in &mut personal {
        *p /= p_sum.max(1.0);
    }

    let mut rank = personal.clone();
    for _ in 0..PAGERANK_ITERS {
        let mut next = vec![0.0_f64; n];
        let mut dangling = 0.0_f64;
        for i in 0..n {
            if adj[i].is_empty() {
                dangling += rank[i];
            } else {
                let share = PAGERANK_DAMPING * rank[i] / (adj[i].len() as f64);
                for &dst in &adj[i] {
                    next[dst] += share;
                }
            }
        }
        for i in 0..n {
            next[i] += (1.0 - PAGERANK_DAMPING + PAGERANK_DAMPING * dangling) * personal[i];
        }
        rank = next;
    }

    // 按 PageRank 分数降序（同分按路径字典序确定性排列）
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| {
        rank[b]
            .partial_cmp(&rank[a])
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| entries[a].rel_path.cmp(&entries[b].rel_path))
    });

    let char_budget = token_budget.saturating_mul(4);
    let mut out = format!("# Repo Map ({n} source files indexed, budget ~{token_budget} tokens)\n");
    let mut included = 0usize;
    for idx in order {
        let entry = &entries[idx];
        if entry.defs.is_empty() {
            continue;
        }
        let mut section = format!("\n{}:\n", entry.rel_path);
        for (kind, name) in entry.defs.iter().take(24) {
            let _ = writeln!(section, "  {kind} {name}");
        }
        if entry.defs.len() > 24 {
            let _ = writeln!(section, "  ... (+{} more symbols)", entry.defs.len() - 24);
        }
        if out.len().saturating_add(section.len()) > char_budget && included > 0 {
            let _ = writeln!(out, "\n... [truncated to token budget]");
            break;
        }
        out.push_str(&section);
        included += 1;
    }
    out
}

fn collect_source_entries(workdir: &Utf8Path) -> Vec<FileEntry> {
    let mut by_path: BTreeMap<String, FileEntry> = BTreeMap::new();
    let walker = WalkBuilder::new(workdir.as_std_path())
        .hidden(true)
        .git_ignore(true)
        .max_depth(Some(8))
        .build();

    for entry in walker.flatten() {
        if by_path.len() >= MAX_SCANNED_FILES {
            break;
        }
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        let path = entry.path();
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        let def_re = match ext.to_ascii_lowercase().as_str() {
            "rs" => &*RUST_DEF_RE,
            "ts" | "tsx" | "js" | "jsx" | "mts" | "mjs" => &*TS_DEF_RE,
            "py" | "pyi" => &*PY_DEF_RE,
            "go" => &*GO_DEF_RE,
            _ => continue,
        };
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.len() > MAX_FILE_BYTES {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(path) else {
            continue;
        };
        let rel = path
            .strip_prefix(workdir.as_std_path())
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let defs: Vec<(String, String)> = def_re
            .captures_iter(&content)
            .filter_map(|cap| {
                let kind = cap.get(1)?.as_str().trim().to_string();
                let name = cap.get(2)?.as_str().to_string();
                Some((kind, name))
            })
            .collect();
        let mut idents: HashSet<String> = HashSet::new();
        for m in IDENT_RE.find_iter(&content) {
            let s = m.as_str();
            if !idents.contains(s) {
                idents.insert(s.to_string());
            }
        }
        by_path.insert(
            rel.clone(),
            FileEntry {
                rel_path: rel,
                defs,
                idents,
            },
        );
    }
    by_path.into_values().collect()
}

/// 注册 `repo.map` 与 `repo.symbol` 增量代码导航工具到 `ToolRegistry`。
pub fn register_repo_map_tool(registry: &mut ToolRegistry) {
    registry.register(Arc::new(RepoMapTool::new()));
    registry.register(Arc::new(crate::symbol_index::RepoSymbolTool::new()));
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;

    #[test]
    fn pagerank_ranks_heavily_referenced_core_module_first() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = camino::Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
        std::fs::write(
            root.join("core.rs"),
            "pub struct EngineConfig {}\npub fn run_engine() {}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("a.rs"),
            "pub fn caller_a() { let _ = EngineConfig {}; run_engine(); }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("b.rs"),
            "pub fn caller_b() { let _ = EngineConfig {}; run_engine(); }\n",
        )
        .unwrap();

        let rendered = build_repo_map(&root, 1500, &[]);
        let core_pos = rendered.find("core.rs:").expect("core.rs listed");
        let a_pos = rendered.find("a.rs:").expect("a.rs listed");
        assert!(
            core_pos < a_pos,
            "core.rs referenced by both a.rs and b.rs must rank above callers:\n{rendered}"
        );
        assert!(rendered.contains("struct EngineConfig"));
        assert!(rendered.contains("fn run_engine"));
    }
}
