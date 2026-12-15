//! MCP 延迟工具发现（Deferred Tool Discovery）。
//!
//! 当外部 MCP server 暴露大量工具（默认超过 [`DEFAULT_DEFERRED_THRESHOLD`] = 15 个）时，
//! 一次性将所有工具的 JSON Schema 注入每轮请求会显著膨胀上下文窗口并降低工具选择精度。
//! 本模块将其折叠为两个轻量化元工具：
//! - `mcp.search_tools`（`SideEffect::None`）：基于 BM25（[`ToolSearchIndex`]）按自然语言关键词检索
//!   最相关的远程工具并返回其完整名称、描述与参数 `input_schema`；
//! - `mcp.call_tool`（`SideEffect::Command`，`is_read_only = false`）：按工具名路由至底层
//!   [`McpToolWrapper`]，完整保留权限审批链、JSON Schema 参数校验、输出截断与审计日志。

use crate::mcp::client::wrapper::McpToolWrapper;
use crate::mcp::server::tool_search::ToolSearchIndex;
use minicoding_core::model::{SideEffect, ToolError, ToolResult, ToolSchema};
use minicoding_core::provider::BoxFuture;
use minicoding_core::tool::{Tool, ToolContext};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

/// 触发延迟发现模式的默认外部 MCP 工具数阈值。
pub const DEFAULT_DEFERRED_THRESHOLD: usize = 15;

/// 默认每次检索返回的最大工具数。
const DEFAULT_TOP_K: usize = 8;

/// MCP 工具按需检索元工具（`mcp.search_tools`，只读）。
pub struct McpSearchToolsTool {
    index: ToolSearchIndex,
    schemas: BTreeMap<String, ToolSchema>,
    meta_schema: ToolSchema,
}

impl McpSearchToolsTool {
    /// 基于已发现的远程 MCP 工具 schema 列表构建检索元工具。
    #[must_use]
    pub fn new(tools: &[ToolSchema]) -> Self {
        let index = ToolSearchIndex::from_schemas(tools);
        let mut schemas = BTreeMap::new();
        for s in tools {
            schemas.insert(s.name.clone(), s.clone());
        }
        let catalog_preview: String = schemas
            .keys()
            .take(30)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        let total = schemas.len();
        let meta_schema = ToolSchema {
            name: "mcp.search_tools".to_string(),
            description: format!(
                "Search {total} deferred external MCP tools by keyword (BM25) and retrieve their full input schemas before invoking them via mcp.call_tool. Available sample: {catalog_preview}"
            ),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Natural-language keywords describing the MCP capability needed"
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 20,
                        "default": DEFAULT_TOP_K
                    }
                },
                "required": ["query"]
            }),
        };
        Self {
            index,
            schemas,
            meta_schema,
        }
    }
}

impl Tool for McpSearchToolsTool {
    fn name(&self) -> &'static str {
        "mcp.search_tools"
    }

    fn schema(&self) -> &ToolSchema {
        &self.meta_schema
    }

    fn side_effect(&self) -> SideEffect {
        SideEffect::None
    }

    fn execute(
        &self,
        input: Value,
        _ctx: &ToolContext,
    ) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
        let query = input
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let limit = input
            .get("limit")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .map_or(DEFAULT_TOP_K, |v| v.clamp(1, 20));
        let results: Vec<Value> = if query.is_empty() {
            self.schemas
                .values()
                .take(limit)
                .map(|s| {
                    json!({
                        "name": s.name,
                        "description": s.description,
                        "input_schema": s.input_schema,
                    })
                })
                .collect()
        } else {
            self.index
                .search(&query, limit)
                .into_iter()
                .filter_map(|hit| self.schemas.get(&hit.name))
                .map(|s| {
                    json!({
                        "name": s.name,
                        "description": s.description,
                        "input_schema": s.input_schema,
                    })
                })
                .collect()
        };
        let total = self.schemas.len();
        Box::pin(async move {
            Ok(ToolResult::ok_json(json!({
                "total_mcp_tools": total,
                "matched": results.len(),
                "tools": results,
            })))
        })
    }
}

/// MCP 延迟工具路由调用元工具（`mcp.call_tool`，始终走完整副作用权限与校验链）。
pub struct McpCallTool {
    wrappers: BTreeMap<String, Arc<McpToolWrapper>>,
    meta_schema: ToolSchema,
}

impl McpCallTool {
    /// 以已构建好的 `McpToolWrapper` 映射表构造延迟调用路由器。
    #[must_use]
    pub fn new(wrappers: Vec<Arc<McpToolWrapper>>) -> Self {
        let mut map = BTreeMap::new();
        for w in wrappers {
            map.insert(w.name().to_string(), w);
        }
        let meta_schema = ToolSchema {
            name: "mcp.call_tool".to_string(),
            description: "Invoke a deferred external MCP tool discovered via mcp.search_tools. Always provide the exact full tool name (mcp__<server>__<tool>) and JSON arguments matching its input_schema.".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "tool": {
                        "type": "string",
                        "description": "Full MCP tool name (mcp__<server>__<tool>)"
                    },
                    "arguments": {
                        "type": "object",
                        "description": "JSON object matching the target tool's input_schema"
                    }
                },
                "required": ["tool"]
            }),
        };
        Self {
            wrappers: map,
            meta_schema,
        }
    }
}

impl Tool for McpCallTool {
    fn name(&self) -> &'static str {
        "mcp.call_tool"
    }

    fn schema(&self) -> &ToolSchema {
        &self.meta_schema
    }

    fn side_effect(&self) -> SideEffect {
        // C-25: conservative default; deferred MCP invocation always runs through the full permission chain.
        SideEffect::Command
    }

    fn is_read_only(&self) -> bool {
        false
    }

    fn execute(
        &self,
        input: Value,
        ctx: &ToolContext,
    ) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
        let Some(tool_name) = input
            .get("tool")
            .and_then(Value::as_str)
            .map(str::to_string)
        else {
            return Box::pin(async {
                Err(ToolError::InvalidInput(
                    "missing required field `tool`".into(),
                ))
            });
        };
        let args = input.get("arguments").cloned().unwrap_or_else(|| json!({}));
        let Some(wrapper) = self.wrappers.get(&tool_name).cloned() else {
            return Box::pin(async move {
                Err(ToolError::NotFound(format!(
                    "deferred MCP tool `{tool_name}` not found; call mcp.search_tools first"
                )))
            });
        };
        let ctx_clone = ctx.clone();
        Box::pin(async move { wrapper.execute(args, &ctx_clone).await })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use minicoding_core::model::ToolContent;

    #[tokio::test]
    async fn search_tools_returns_relevant_mcp_schemas() {
        let schemas = vec![
            ToolSchema {
                name: "mcp__github__create_issue".into(),
                description: "Create a GitHub issue in a repository".into(),
                input_schema: json!({"type": "object", "properties": {"title": {"type": "string"}}}),
            },
            ToolSchema {
                name: "mcp__postgres__query".into(),
                description: "Run read-only SQL query against PostgreSQL".into(),
                input_schema: json!({"type": "object", "properties": {"sql": {"type": "string"}}}),
            },
        ];
        let tool = McpSearchToolsTool::new(&schemas);
        let ctx = ToolContext::new(".".into(), "s1".into());
        let res = tool
            .execute(json!({"query": "github issue", "limit": 5}), &ctx)
            .await
            .expect("search ok");
        let ToolContent::Json(val) = res.content else {
            panic!("expected json");
        };
        let matched = val["tools"].as_array().expect("tools array");
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0]["name"], "mcp__github__create_issue");
    }
}
