//! `memory.read` 只读工具：配合 `AutoMemoryContributor` 主题索引指针表按需读取完整记忆条目或执行 BM25 检索。

use minicoding_core::model::{SideEffect, ToolError, ToolResult, ToolSchema};
use minicoding_core::provider::BoxFuture;
use minicoding_core::tool::{RenderIntent, Tool, ToolContext};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

/// 按需记忆读取抽象（`dyn` 兼容，与 `AutoMemoryWriter` 配套）。
pub trait AutoMemoryReader: Send + Sync {
    /// 按 `topic` 精确（忽略大小写）读取完整渲染条目。
    ///
    /// # Errors
    /// 存储读取失败时返回 `ToolError`。
    fn read_by_topic(&self, topic: String) -> BoxFuture<'_, Result<Option<String>, ToolError>>;

    /// 按关键词/自然语言执行 BM25 检索，返回最多 `limit` 条完整记忆正文。
    ///
    /// # Errors
    /// 检索失败时返回 `ToolError`。
    fn search_entries(
        &self,
        query: String,
        limit: usize,
    ) -> BoxFuture<'_, Result<Vec<String>, ToolError>>;
}

/// `memory.read` 只读工具：按 `topic` 或 `query` 从 SQLite 持久化记忆池按需拉取完整条目。
pub struct MemoryRead {
    schema: ToolSchema,
    reader: Arc<dyn AutoMemoryReader>,
}

impl MemoryRead {
    /// 构造 `memory.read` 工具实例。
    #[must_use]
    pub fn new(reader: Arc<dyn AutoMemoryReader>) -> Self {
        let schema = ToolSchema {
            name: "memory.read".to_string(),
            description: "按需读取跨会话持久化记忆的完整正文：传入 `topic` 精确拉取主题索引指针表中的单条记忆，或传入 `query` 执行 SQLite FTS5 BM25 检索。".to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "topic": {
                        "type": "string",
                        "description": "要展开读取的记忆主题键（来自 <auto_memory> 主题索引表）。"
                    },
                    "query": {
                        "type": "string",
                        "description": "BM25 全文检索查询词（未提供 topic 时按相关度返回匹配全文）。"
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 10,
                        "default": 5,
                        "description": "检索最多返回条目数（默认 5）。"
                    }
                }
            }),
        };
        Self { schema, reader }
    }
}

#[derive(Deserialize)]
struct MemoryReadInput {
    #[serde(default)]
    topic: Option<String>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default = "default_limit")]
    limit: usize,
}

const fn default_limit() -> usize {
    5
}

impl Tool for MemoryRead {
    fn name(&self) -> &'static str {
        "memory.read"
    }

    fn schema(&self) -> &ToolSchema {
        &self.schema
    }

    fn side_effect(&self) -> SideEffect {
        SideEffect::None
    }

    fn execute(
        &self,
        input: serde_json::Value,
        ctx: &ToolContext,
    ) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
        let max_out = ctx.max_output_bytes;
        Box::pin(async move {
            let args: MemoryReadInput = serde_json::from_value(input)
                .map_err(|e| ToolError::InvalidInput(e.to_string()))?;
            let topic = args
                .topic
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let query = args
                .query
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if topic.is_none() && query.is_none() {
                return Err(ToolError::InvalidInput(
                    "memory.read requires `topic` or `query`".to_string(),
                ));
            }
            if let Some(t) = topic {
                if let Some(body) = self.reader.read_by_topic(t.to_string()).await? {
                    let (text, truncated) = crate::util::truncate_output(body, max_out);
                    let mut res = ToolResult::ok_text(text);
                    res.metadata.truncated = truncated;
                    return Ok(res);
                }
                if query.is_none() {
                    return Ok(ToolResult::ok_text(format!(
                        "(no memory entry found for topic `{t}`)"
                    )));
                }
            }
            let q = query.unwrap_or_default();
            let limit = args.limit.clamp(1, 10);
            let hits = self.reader.search_entries(q.to_string(), limit).await?;
            if hits.is_empty() {
                return Ok(ToolResult::ok_text(format!(
                    "(no memory entries matching `{q}`)"
                )));
            }
            let (text, truncated) = crate::util::truncate_output(hits.join("\n\n"), max_out);
            let mut res = ToolResult::ok_text(text);
            res.metadata.truncated = truncated;
            Ok(res)
        })
    }

    fn render_output(&self, result: &ToolResult) -> RenderIntent {
        RenderIntent::default_for(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{AutoMemoryWriter, InMemoryAutoMemory, MemoryCategory};
    use camino::Utf8PathBuf;

    fn make_ctx() -> ToolContext {
        ToolContext::new(Utf8PathBuf::from("."), "test-session".to_string())
    }

    fn text_of(res: &ToolResult) -> &str {
        match &res.content {
            minicoding_core::model::ToolContent::Text(t) => t,
            _ => "",
        }
    }

    #[tokio::test]
    async fn memory_read_fetches_by_topic_and_query() {
        let store = Arc::new(InMemoryAutoMemory::new());
        store
            .add_entry(
                "sqlite-wal".to_string(),
                "Always keep SQLite WAL enabled with busy_timeout=5000".to_string(),
                MemoryCategory::Decision,
                0.9,
                None,
            )
            .await
            .unwrap();

        let tool = MemoryRead::new(store);
        let by_topic = tool
            .execute(json!({ "topic": "sqlite-wal" }), &make_ctx())
            .await
            .unwrap();
        assert!(text_of(&by_topic).contains("busy_timeout=5000"));

        let by_query = tool
            .execute(json!({ "query": "busy_timeout" }), &make_ctx())
            .await
            .unwrap();
        assert!(text_of(&by_query).contains("sqlite-wal"));

        let err = tool.execute(json!({}), &make_ctx()).await.unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput(_)));
    }
}
