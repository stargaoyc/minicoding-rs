//! 纯 Rust 增量代码骨架图与离线符号导航工具（`repo.map`）。
//!
//! 借鉴 Aider Repo Map 的符号图 + Personalized `PageRank` 思路，但完全基于已有纯 Rust 依赖
//! （`ignore` + `regex`），零 C 编译器 / `tree-sitter` 依赖：
//! - 扫描工作区受 gitignore 约束的源码文件（Rust / TypeScript / JavaScript / Python / Go）；
//! - 提取顶层函数/结构体/枚举/Trait/类/接口定义与跨文件标识符引用边；
//! - 执行 15 轮 Personalized PageRank（支持 `focus_files` 加权偏置），按核心度排序；
//! - 在 `token_budget`（默认 1500 tokens ≈ 6000 字符）内输出紧凑代码骨架，帮助模型冷启动快速定位。

use camino::Utf8Path;
use minicoding_core::model::{SideEffect, ToolError, ToolResult, ToolSchema};
use minicoding_core::provider::BoxFuture;
use minicoding_core::tool::{Tool, ToolContext, ToolRegistry};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;

/// 默认输出 token 预算（按 ~4 字符/token 换算）。
const DEFAULT_TOKEN_BUDGET: usize = 1500;
/// 最多参与 `PageRank` 构图的文件数（防超大 monorepo 拖慢工具调用，C-07）。
const MAX_SCANNED_FILES: usize = 400;
/// `PageRank` 阻尼系数。
const PAGERANK_DAMPING: f64 = 0.85;
/// `PageRank` 幂迭代轮次。
const PAGERANK_ITERS: usize = 15;

#[derive(Debug, Clone)]
struct FileEntry {
    rel_path: String,
    defs: Arc<[crate::symbol_index::SymbolEntry]>,
    idents: Arc<HashSet<String>>,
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
    /// 构造统一的代码骨架与符号导航只读工具（`repo.map`，合并原 `repo.symbol` 的全部子动作）。
    #[must_use]
    pub fn new() -> Self {
        let schema = ToolSchema {
            name: "repo.map".to_string(),
            description: "Unified offline code navigation & symbol index tool across Rust/TS/JS/Python/Go repositories (shared mtime-cached index). Default `action=\"map\"` returns a PageRank-ranked repository skeleton map; also supports `action=\"search\"` (fuzzy symbol search), `definition` (jump to file:line:col with snippet), `references` (cross-file call sites), and `outline` (single-file symbol tree).".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["map", "search", "definition", "references", "outline"],
                        "default": "map",
                        "description": "Operation mode: `map` (default PageRank repo skeleton), `search`, `definition`, `references`, or `outline`."
                    },
                    "token_budget": {
                        "type": "integer",
                        "minimum": 200,
                        "maximum": 8000,
                        "default": DEFAULT_TOKEN_BUDGET,
                        "description": "For `action=\"map\"`: approximate token budget for the rendered repository map."
                    },
                    "focus_files": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "For `action=\"map\"`: optional workspace-relative paths to personalize PageRank bias."
                    },
                    "query": {
                        "type": "string",
                        "description": "For `search`/`definition`/`references`: symbol name or fuzzy query (supports `Scope::method`)."
                    },
                    "path": {
                        "type": "string",
                        "description": "For `outline` (required) or `definition`/`references` with `line`+`character`: workspace-relative file path."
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
                        "default": 30,
                        "description": "For symbol actions: maximum number of results to return."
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
        let ctx_cloned = ctx.clone();
        Box::pin(async move {
            let action = input
                .get("action")
                .and_then(Value::as_str)
                .map_or("map", str::trim)
                .to_ascii_lowercase();
            if action != "map" && !action.is_empty() {
                return crate::symbol_index::execute_symbol_action(&action, input, &ctx_cloned)
                    .await;
            }

            let workdir = ctx_cloned.workdir;
            let canceller = ctx_cloned.canceller;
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

            let map_text = tokio::select! {
                () = canceller.cancelled() => return Err(ToolError::Cancelled),
                res = tokio::task::spawn_blocking(move || {
                    build_repo_map(&workdir, token_budget, &focus_files)
                }) => res.map_err(|e| ToolError::Exec(format!("repo.map task failed: {e}")))?,
            };

            let max_output_bytes = ctx_cloned.max_output_bytes;
            let (text, truncated) = crate::util::truncate_output(map_text, max_output_bytes);
            let bytes = text.len();
            let mut res = ToolResult::ok_text(text);
            res.metadata.truncated = truncated;
            res.metadata.bytes = bytes;
            Ok(res)
        })
    }
}

/// 扫描工作区、计算 Personalized `PageRank` 并按预算渲染代码骨架图。
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn build_repo_map(workdir: &Utf8Path, token_budget: usize, focus_files: &[String]) -> String {
    let entries = collect_source_entries(workdir, focus_files);
    if entries.is_empty() {
        return "(no supported source files found in workspace)".to_string();
    }

    // 符号名 -> 定义该符号的文件索引列表（借用 `&str`，零 String 堆克隆）
    let mut symbol_definers: HashMap<&str, Vec<usize>> = HashMap::new();
    for (idx, entry) in entries.iter().enumerate() {
        for sym in entry.defs.iter() {
            symbol_definers
                .entry(sym.name.as_str())
                .or_default()
                .push(idx);
        }
    }

    // 构建有向引用图：若文件 i 引用了文件 j 定义的符号，则添加边 i -> j
    let n = entries.len();
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (src, entry) in entries.iter().enumerate() {
        let mut targets: HashSet<usize> = HashSet::new();
        for ident in entry.idents.iter() {
            if let Some(definers) = symbol_definers.get(ident.as_str()) {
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
        for sym in entry.defs.iter().take(24) {
            let _ = writeln!(section, "  {} {}", sym.kind, sym.name);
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

fn collect_source_entries(workdir: &Utf8Path, focus_files: &[String]) -> Vec<FileEntry> {
    crate::symbol_index::snapshot_repo_map_entries(workdir, MAX_SCANNED_FILES, focus_files)
        .into_iter()
        .map(|(rel_path, defs, idents)| FileEntry {
            rel_path,
            defs,
            idents,
        })
        .collect()
}

/// 注册统一代码导航与增量符号索引工具（`repo.map`）到 `ToolRegistry`。
pub fn register_repo_map_tool(registry: &mut ToolRegistry) {
    registry.register(Arc::new(RepoMapTool::new()));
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

    #[tokio::test]
    async fn unified_repo_map_handles_default_map_and_symbol_actions() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = camino::Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).unwrap();
        std::fs::write(
            root.join("svc.rs"),
            "pub struct BillingEngine {}\nimpl BillingEngine {\n    pub fn charge(&self) {}\n}\n",
        )
        .unwrap();
        let tool = RepoMapTool::new();
        let ctx = ToolContext::new(root, "s1".to_string());

        let map_res = tool.execute(json!({}), &ctx).await.expect("default map");
        let minicoding_core::model::ToolContent::Text(map_txt) = map_res.content else {
            panic!("expected text");
        };
        assert!(map_txt.contains("BillingEngine"));

        let def_res = tool
            .execute(
                json!({ "action": "definition", "query": "BillingEngine::charge" }),
                &ctx,
            )
            .await
            .expect("definition");
        let minicoding_core::model::ToolContent::Text(def_txt) = def_res.content else {
            panic!("expected text");
        };
        assert!(def_txt.contains("svc.rs:3"));

        let out_res = tool
            .execute(json!({ "action": "outline", "path": "svc.rs" }), &ctx)
            .await
            .expect("outline");
        let minicoding_core::model::ToolContent::Text(out_txt) = out_res.content else {
            panic!("expected text");
        };
        assert!(out_txt.contains("BillingEngine::charge"));
    }
}
