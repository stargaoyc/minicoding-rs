//! 按需展开延迟工具 Schema（Deferred Tool Loading，`tool.search`，RFC-0008 Track 1）。
//!
//! 解决默认 `ToolProfile::Full` 下首轮一次性灌入 25+ 工具（及 MCP 远端工具）导致的
//! 首轮 Token 膨胀与工具选择分心问题：
//! - 首轮仅下发核心高频工具与 `tool.search`，其余低频/外部工具仅以极简名称目录提示；
//! - 模型调用 `tool.search` 按关键词或精确名称检索时，本工具把命中工具加入共享
//!   `expanded_deferred` 集合并返回完整 JSON Schema，下一轮 LLM 请求自动携带其完整定义；
//! - 仅持有 `Arc<RwLock<BTreeMap<String, ToolSchema>>>` 与 `Arc<RwLock<BTreeSet<String>>>`，
//!   绝不持有 `Arc<dyn Tool>`，数学上杜绝 `ToolRegistry <-> ToolSearch` 引用环。

use crate::model::{SideEffect, ToolError, ToolResult, ToolSchema};
use crate::provider::BoxFuture;
use crate::tool::{RenderIntent, Tool, ToolContext};
use serde::Deserialize;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

/// 默认单次 `tool.search` 返回并展开的最大工具数。
const DEFAULT_TOP_K: usize = 6;
/// 单次 `tool.search` 允许展开的硬上限（防模型一次拉全量失去裁剪意义）。
const MAX_TOP_K: usize = 16;

/// 判断某工具名是否属于低频/外部延迟加载类别。
///
/// 仅对已知扩展工具与外部 `mcp__*` 工具延迟展开；核心高频开发工具及未知/自定义单测工具始终直接暴露。
#[must_use]
pub fn is_deferrable_tool(name: &str) -> bool {
    name.starts_with("web.")
        || name.starts_with("lsp.")
        || name.starts_with("mcp__")
        || matches!(
            name,
            "shell.background" | "shell.output" | "shell.kill" | "memory.write" | "ui.ask"
        )
}

/// 内置只读元工具 `tool.search`：按需检索并展开延迟工具的完整 JSON Schema。
pub struct ToolSearch {
    schema: ToolSchema,
    catalog: Arc<RwLock<BTreeMap<String, ToolSchema>>>,
    expanded: Arc<RwLock<BTreeSet<String>>>,
}

impl ToolSearch {
    /// 由 [`crate::tool::ToolRegistry::build_tool_search`] 构造，共享纯值目录与展开集合（零 `Arc` 环）。
    #[must_use]
    pub(crate) fn new(
        catalog: Arc<RwLock<BTreeMap<String, ToolSchema>>>,
        expanded: Arc<RwLock<BTreeSet<String>>>,
    ) -> Self {
        let schema = ToolSchema {
            name: "tool.search".to_string(),
            description: "Search and expand full JSON schemas for deferred tools (such as web.*, lsp.*, shell.background/output/kill, memory.write, ui.ask, or mcp__* tools). Call with `names` for exact lookup or `query` for keyword search; matched tools are loaded into your active toolset immediately for subsequent turns.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Natural-language or keyword query (e.g. \"fetch web page\", \"lsp diagnostics\", \"background shell\")."
                    },
                    "names": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Exact deferred tool names to expand directly (e.g. [\"web.fetch\", \"lsp.diagnostics\"])."
                    },
                    "top_k": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 16,
                        "description": "Maximum number of tools to expand (default 6, max 16)."
                    }
                }
            }),
        };
        Self {
            schema,
            catalog,
            expanded,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct ToolSearchInput {
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    names: Vec<String>,
    #[serde(default)]
    top_k: Option<usize>,
}

impl Tool for ToolSearch {
    fn name(&self) -> &'static str {
        "tool.search"
    }

    fn schema(&self) -> &ToolSchema {
        &self.schema
    }

    fn side_effect(&self) -> SideEffect {
        SideEffect::None
    }

    fn execute(
        &self,
        params: serde_json::Value,
        _ctx: &ToolContext,
    ) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
        let catalog = Arc::clone(&self.catalog);
        let expanded = Arc::clone(&self.expanded);
        Box::pin(async move {
            let input: ToolSearchInput = serde_json::from_value(params)
                .map_err(|e| ToolError::InvalidInput(format!("invalid tool.search input: {e}")))?;
            let limit = input.top_k.unwrap_or(DEFAULT_TOP_K).clamp(1, MAX_TOP_K);

            let snapshot: Vec<ToolSchema> = {
                let guard = catalog
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard
                    .values()
                    .filter(|s| is_deferrable_tool(&s.name))
                    .cloned()
                    .collect()
            };

            if snapshot.is_empty() {
                return Ok(ToolResult::ok_text(
                    "No deferred tools are registered in this session.",
                ));
            }

            let mut matched: Vec<ToolSchema> = Vec::new();
            let mut seen = BTreeSet::new();

            // 1. 精确名称优先匹配
            for req_name in &input.names {
                let trimmed = req_name.trim();
                if let Some(found) = snapshot.iter().find(|s| s.name == trimmed)
                    && seen.insert(found.name.clone())
                {
                    matched.push(found.clone());
                }
            }

            // 2. 关键词打分检索（名称权重 x3、参数键 x2、描述 x1，CJK + ASCII 兼容）
            if let Some(q) = input
                .query
                .as_deref()
                .map(str::trim)
                .filter(|q| !q.is_empty())
            {
                let q_tokens = tokenize_query(q);
                if !q_tokens.is_empty() {
                    let mut scored: Vec<(usize, &ToolSchema)> = snapshot
                        .iter()
                        .filter(|s| !seen.contains(&s.name))
                        .filter_map(|s| {
                            let score = score_schema(s, &q_tokens);
                            (score > 0).then_some((score, s))
                        })
                        .collect();
                    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
                    for (_, schema) in scored.into_iter().take(limit.saturating_sub(matched.len()))
                    {
                        if seen.insert(schema.name.clone()) {
                            matched.push(schema.clone());
                        }
                    }
                }
            }

            // 3. 若既未传 names 也未传 query，列出全部延迟工具摘要（不展开）
            if input.names.is_empty() && input.query.as_deref().is_none_or(|q| q.trim().is_empty())
            {
                let summary: Vec<serde_json::Value> = snapshot
                    .iter()
                    .map(|s| {
                        json!({
                            "name": s.name,
                            "description": s.description.lines().next().unwrap_or(""),
                        })
                    })
                    .collect();
                let payload = json!({
                    "expanded": [],
                    "available_deferred": summary,
                    "hint": "Call tool.search with `names` or `query` to expand full schemas."
                });
                return Ok(ToolResult::ok_text(
                    serde_json::to_string_pretty(&payload).unwrap_or_default(),
                ));
            }

            // 4. 将命中工具标记为已展开，下一轮 LLM 请求自动携带完整 JSON Schema
            {
                let mut exp = expanded
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                for s in &matched {
                    exp.insert(s.name.clone());
                }
            }

            let expanded_names: Vec<&str> = matched.iter().map(|s| s.name.as_str()).collect();
            let payload = json!({
                "expanded": expanded_names,
                "schemas": matched,
                "note": if expanded_names.is_empty() {
                    "No deferred tools matched your query."
                } else {
                    "Expanded tools are now loaded into your active toolset and ready to call."
                }
            });
            Ok(ToolResult::ok_text(
                serde_json::to_string_pretty(&payload).unwrap_or_default(),
            ))
        })
    }

    fn render_output(&self, result: &ToolResult) -> RenderIntent {
        RenderIntent::default_for(result)
    }
}

fn score_schema(schema: &ToolSchema, query_tokens: &[String]) -> usize {
    let name_tokens = tokenize_query(&schema.name);
    let desc_tokens = tokenize_query(&schema.description);
    let param_tokens: Vec<String> = schema
        .input_schema
        .get("properties")
        .and_then(|p| p.as_object())
        .map_or_default(|obj| obj.keys().flat_map(|k| tokenize_query(k)).collect());

    let mut total = 0usize;
    for qt in query_tokens {
        if name_tokens
            .iter()
            .any(|t| t == qt || t.contains(qt.as_str()))
        {
            total += 3;
        }
        if param_tokens.iter().any(|t| t == qt) {
            total += 2;
        }
        if desc_tokens.iter().any(|t| t == qt) {
            total += 1;
        }
    }
    total
}

fn tokenize_query(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut word = String::new();
    for ch in text.chars() {
        if is_cjk(ch) {
            if !word.is_empty() {
                tokens.push(std::mem::take(&mut word));
            }
            tokens.push(ch.to_string());
        } else if ch.is_alphanumeric() {
            word.push(ch.to_ascii_lowercase());
        } else if !word.is_empty() {
            tokens.push(std::mem::take(&mut word));
        }
    }
    if !word.is_empty() {
        tokens.push(word);
    }
    tokens
}

const fn is_cjk(ch: char) -> bool {
    matches!(
        ch,
        '\u{4E00}'..='\u{9FFF}'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{3040}'..='\u{30FF}'
            | '\u{AC00}'..='\u{D7AF}'
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use crate::config::ToolProfile;
    use crate::tool::ToolRegistry;
    use serde_json::json;

    struct DummyTool {
        name: &'static str,
        schema: ToolSchema,
    }

    impl DummyTool {
        fn new(name: &'static str, desc: &str, prop: &str) -> Self {
            Self {
                name,
                schema: ToolSchema {
                    name: name.to_string(),
                    description: desc.to_string(),
                    input_schema: json!({
                        "type": "object",
                        "properties": { prop: { "type": "string" } }
                    }),
                },
            }
        }
    }

    impl Tool for DummyTool {
        fn name(&self) -> &str {
            self.name
        }
        fn schema(&self) -> &ToolSchema {
            &self.schema
        }
        fn side_effect(&self) -> SideEffect {
            SideEffect::None
        }
        fn execute(
            &self,
            _params: serde_json::Value,
            _ctx: &ToolContext,
        ) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
            Box::pin(async { Ok(ToolResult::ok_text("ok")) })
        }
    }

    #[tokio::test]
    async fn deferred_tools_hidden_initially_and_expanded_via_tool_search() {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(DummyTool::new(
            "fs.read",
            "Read file contents",
            "path",
        )));
        reg.register(Arc::new(DummyTool::new(
            "web.fetch",
            "Fetch remote webpage URL",
            "url",
        )));
        reg.register(Arc::new(DummyTool::new(
            "lsp.diagnostics",
            "Query compiler diagnostics",
            "file",
        )));
        reg.register(Arc::new(DummyTool::new(
            "mcp__github__list_issues",
            "List GitHub repository issues",
            "repo",
        )));
        reg.register_tool_search();

        // 首轮：仅下发核心工具 + tool.search，延迟工具进入 deferred_tool_names 目录
        let initial = reg.schemas_for_request(ToolProfile::Full, true);
        let initial_names: Vec<&str> = initial.iter().map(|s| s.name.as_str()).collect();
        assert!(initial_names.contains(&"fs.read"));
        assert!(initial_names.contains(&"tool.search"));
        assert!(!initial_names.contains(&"web.fetch"));
        assert!(!initial_names.contains(&"lsp.diagnostics"));
        assert!(!initial_names.contains(&"mcp__github__list_issues"));

        let deferred = reg.deferred_tool_names(ToolProfile::Full, true);
        assert_eq!(
            deferred,
            vec![
                "lsp.diagnostics".to_string(),
                "mcp__github__list_issues".to_string(),
                "web.fetch".to_string()
            ]
        );

        // 禁用 deferred_tools 时回退全量下发
        let all = reg.schemas_for_request(ToolProfile::Full, false);
        assert_eq!(all.len(), 5);

        // 模型调用 tool.search 按关键词展开 web.fetch 与按精确名展开 lsp.diagnostics
        let ctx = ToolContext::new(camino::Utf8PathBuf::from("."), "sess-test".to_string());
        let search_tool = reg.get("tool.search").expect("tool.search registered");
        let res = search_tool
            .execute(
                json!({
                    "query": "fetch webpage url",
                    "names": ["lsp.diagnostics"]
                }),
                &ctx,
            )
            .await
            .expect("tool.search execute ok");
        let body = format!("{:?}", res.content);
        assert!(body.contains("web.fetch"), "should return web.fetch schema");
        assert!(
            body.contains("lsp.diagnostics"),
            "should return lsp.diagnostics schema"
        );

        // 下一轮请求自动携带已展开工具，未展开的 mcp 工具仍保持延迟
        let next = reg.schemas_for_request(ToolProfile::Full, true);
        let next_names: Vec<&str> = next.iter().map(|s| s.name.as_str()).collect();
        assert!(next_names.contains(&"web.fetch"));
        assert!(next_names.contains(&"lsp.diagnostics"));
        assert!(!next_names.contains(&"mcp__github__list_issues"));

        let remaining = reg.deferred_tool_names(ToolProfile::Full, true);
        assert_eq!(remaining, vec!["mcp__github__list_issues".to_string()]);
    }
}
