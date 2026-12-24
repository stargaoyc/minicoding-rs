//! `memory.write` 工具实现。

use minicoding_core::model::{SideEffect, ToolError, ToolResult, ToolSchema};
use minicoding_core::provider::BoxFuture;
use minicoding_core::tool::{RenderIntent, Tool, ToolContext};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

/// 写入目标（默认统一写入 `Auto` 结构化记忆池，按 C-27 指令检测自动触发审批；显式 `long_term` 保留作兼容全量覆盖）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryWriteTarget {
    /// 长期记忆（兼容选项：全量覆盖 `long_term.md`，始终经 `Ask` 权限）。
    LongTerm,
    /// 统一默认记忆池（结构化条目按 `topic` 去重落库 SQLite `auto_memories`，非指令内容 `Allow`，指令性内容经 C-27 降级 `Ask`）。
    #[default]
    Auto,
}

/// Auto memory 条目类别（对应 `design.md` §8.7 触发场景）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryCategory {
    /// 用户修正 Agent 错误。
    Correction,
    /// Agent 反复踩坑。
    Pitfall,
    /// 用户显式偏好。
    Pref,
    /// 项目架构决策。
    Decision,
}

/// Auto memory 写入抽象（`dyn` 兼容）。
///
/// 默认实现 [`InMemoryAutoMemory`] 非持久化；Runtime 可注入来自 `minicoding-memory`
/// 的 `AutoMemory` 持久化实现。
pub trait AutoMemoryWriter: Send + Sync {
    /// 添加/更新条目（按 `topic` 去重），返回写入后条目数。
    ///
    /// `source` 为条目知识的来源文件路径（`memory.write` 的 `source` 参数，
    /// 渲染时源文件 mtime 变更自动标陈旧）；未知来源传 `None`。
    ///
    /// # Errors
    /// IO 或序列化失败时返回 `ToolError`。
    fn add_entry(
        &self,
        topic: String,
        content: String,
        category: MemoryCategory,
        confidence: f64,
        source: Option<String>,
    ) -> BoxFuture<'_, Result<usize, ToolError>>;
}

/// 内存 Auto memory 条目（topic, content, category, confidence, source）。
type InMemoryEntry = (String, String, MemoryCategory, f64, Option<String>);

/// 内存 Auto memory 存储（默认，非持久化）。
#[derive(Default)]
pub struct InMemoryAutoMemory {
    entries: tokio::sync::Mutex<Vec<InMemoryEntry>>,
}

impl InMemoryAutoMemory {
    /// 创建空存储。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl AutoMemoryWriter for InMemoryAutoMemory {
    fn add_entry(
        &self,
        topic: String,
        content: String,
        category: MemoryCategory,
        confidence: f64,
        source: Option<String>,
    ) -> BoxFuture<'_, Result<usize, ToolError>> {
        Box::pin(async move {
            let mut entries = self.entries.lock().await;
            let confidence = confidence.clamp(0.0, 1.0);
            if let Some(slot) = entries.iter_mut().find(|(t, _, _, _, _)| *t == topic) {
                slot.1 = content;
                slot.3 = (slot.3 + 0.1).min(1.0);
                // 来源文件随新证据更新
                slot.4 = source;
            } else {
                entries.push((topic, content, category, confidence, source));
            }
            Ok(entries.len())
        })
    }
}

impl super::read::AutoMemoryReader for InMemoryAutoMemory {
    fn read_by_topic(&self, topic: String) -> BoxFuture<'_, Result<Option<String>, ToolError>> {
        Box::pin(async move {
            let entries = self.entries.lock().await;
            let found = entries
                .iter()
                .find(|(t, _, _, _, _)| t.eq_ignore_ascii_case(&topic))
                .map(|(t, c, cat, conf, _)| {
                    format!("## [{cat:?}] {t}\n\n{c}\n\n- confidence: {conf:.2}\n")
                });
            Ok(found)
        })
    }

    fn search_entries(
        &self,
        query: String,
        limit: usize,
    ) -> BoxFuture<'_, Result<Vec<String>, ToolError>> {
        Box::pin(async move {
            let q_lower = query.to_ascii_lowercase();
            let entries = self.entries.lock().await;
            let hits = entries
                .iter()
                .filter(|(t, c, _, _, _)| {
                    t.to_ascii_lowercase().contains(&q_lower)
                        || c.to_ascii_lowercase().contains(&q_lower)
                })
                .take(limit)
                .map(|(t, c, cat, conf, _)| {
                    format!("## [{cat:?}] {t}\n\n{c}\n\n- confidence: {conf:.2}\n")
                })
                .collect();
            Ok(hits)
        })
    }
}

/// `memory.write` 工具：统一写入跨会话结构化记忆池（SQLite `state.db::auto_memories` 单一真相源）。
pub struct MemoryWrite {
    schema: ToolSchema,
    auto: Arc<dyn AutoMemoryWriter>,
}

impl MemoryWrite {
    /// 构造 `memory.write` 工具（统一写入单一结构化记忆池）。
    #[must_use]
    pub fn new(auto: Arc<dyn AutoMemoryWriter>) -> Self {
        let schema = ToolSchema {
            name: "memory.write".to_string(),
            description:
                "写入跨会话持久化记忆（统一写入 SQLite 结构化记忆池，按 topic 去重更新；非指令性事实自动放行，含指令/规范模式的内容按 C-27 降级人工审批）。"
                    .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "content": {
                        "type": "string",
                        "description": "待记录的记忆正文。"
                    },
                    "topic": {
                        "type": "string",
                        "description": "可选条目主题键，用于去重与更新（省略时取正文前缀）。"
                    },
                    "category": {
                        "type": "string",
                        "enum": ["correction", "pitfall", "pref", "decision"],
                        "description": "可选条目类别（默认 pref）。"
                    },
                    "confidence": {
                        "type": "number",
                        "minimum": 0.0,
                        "maximum": 1.0,
                        "description": "可选置信度 [0.0, 1.0]，默认 0.5。"
                    },
                    "source": {
                        "type": "string",
                        "description": "可选来源文件路径（如刚读取的 src/main.rs，源文件变更时自动标陈旧）。"
                    },
                    "target": {
                        "type": "string",
                        "enum": ["auto", "long_term"],
                        "description": "可选历史兼容字段（统一写入单一结构化记忆池；传 long_term 时默认以高置信度 decision 记录）。"
                    }
                },
                "required": ["content"]
            }),
        };
        Self { schema, auto }
    }
}

/// 工具输入（反序列化）。
#[derive(Deserialize)]
struct MemoryWriteInput {
    #[serde(default)]
    target: MemoryWriteTarget,
    content: String,
    /// 仅 auto 需要。
    #[serde(default)]
    topic: Option<String>,
    #[serde(default)]
    category: Option<MemoryCategory>,
    #[serde(default = "default_confidence")]
    confidence: f64,
    /// 条目知识的来源文件路径（如被阅读的 `src/main.rs`）；渲染时
    /// 源文件 mtime 变更自动标陈旧。未知来源省略。
    #[serde(default)]
    source: Option<String>,
}

/// `confidence` 默认值。
const fn default_confidence() -> f64 {
    0.5
}

impl Tool for MemoryWrite {
    fn name(&self) -> &'static str {
        "memory.write"
    }

    fn schema(&self) -> &ToolSchema {
        &self.schema
    }

    fn side_effect(&self) -> SideEffect {
        SideEffect::FileWrite
    }

    fn execute(
        &self,
        input: serde_json::Value,
        _ctx: &ToolContext,
    ) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
        Box::pin(async move {
            let args: MemoryWriteInput = serde_json::from_value(input)
                .map_err(|e| ToolError::InvalidInput(e.to_string()))?;

            let (topic, category, confidence) = match args.target {
                MemoryWriteTarget::LongTerm => (
                    args.topic.unwrap_or_else(|| "long-term".to_string()),
                    args.category.unwrap_or(MemoryCategory::Decision),
                    args.confidence.max(0.95),
                ),
                MemoryWriteTarget::Auto => (
                    args.topic
                        .unwrap_or_else(|| args.content.chars().take(20).collect()),
                    args.category.unwrap_or(MemoryCategory::Pref),
                    args.confidence,
                ),
            };
            let count = self
                .auto
                .add_entry(
                    topic,
                    args.content.clone(),
                    category,
                    confidence,
                    args.source.clone(),
                )
                .await?;
            Ok(ToolResult::ok_text(format!(
                "memory entry saved (total {count} entries)"
            )))
        })
    }

    /// 渲染意图：写入确认消息，文本直出。
    fn render_output(&self, result: &ToolResult) -> RenderIntent {
        RenderIntent::default_for(result)
    }
}

/// 从 `ToolResult` 提取文本内容（测试辅助）。
#[cfg(test)]
fn result_text(result: &ToolResult) -> &str {
    match &result.content {
        minicoding_core::model::ToolContent::Text(t) => t,
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use camino::Utf8PathBuf;
    use minicoding_core::tool::ToolContext;

    fn make_tool() -> MemoryWrite {
        MemoryWrite::new(Arc::new(InMemoryAutoMemory::new()))
    }

    fn make_ctx() -> ToolContext {
        ToolContext::new(Utf8PathBuf::from("."), "test-session".to_string())
    }

    #[tokio::test]
    async fn write_long_term_target_maps_to_unified_pool() {
        let tool = make_tool();
        let input = json!({
            "target": "long_term",
            "content": "user prefers dark theme"
        });
        let result = tool.execute(input, &make_ctx()).await.unwrap();
        assert!(result_text(&result).contains("total 1 entries"));
    }

    #[tokio::test]
    async fn write_auto_adds_entry() {
        let tool = make_tool();
        let input = json!({
            "target": "auto",
            "content": "prefer 4-space indent",
            "topic": "indent-style",
            "category": "pref",
            "confidence": 0.8
        });
        let result = tool.execute(input, &make_ctx()).await.unwrap();
        let text = result_text(&result);
        assert!(text.contains("memory entry saved"));
        assert!(text.contains("total 1 entries"));
    }

    #[tokio::test]
    async fn write_auto_dedup_by_topic() {
        let tool = make_tool();
        let ctx = make_ctx();
        // 第一次写入。
        tool.execute(
            json!({"target": "auto", "content": "v1", "topic": "t", "category": "pref"}),
            &ctx,
        )
        .await
        .unwrap();
        // 同 topic 第二次写入（更新）。
        let result = tool
            .execute(
                json!({"target": "auto", "content": "v2", "topic": "t", "category": "pref"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(result_text(&result).contains("total 1 entries"));
    }

    #[tokio::test]
    async fn write_auto_defaults_confidence_and_category() {
        let tool = make_tool();
        let input = json!({
            "target": "auto",
            "content": "some note",
            "topic": "note"
        });
        let result = tool.execute(input, &make_ctx()).await.unwrap();
        assert!(result_text(&result).contains("total 1 entries"));
    }

    #[tokio::test]
    async fn write_auto_without_topic_uses_content_prefix() {
        let tool = make_tool();
        let input = json!({
            "target": "auto",
            "content": "a short note"
        });
        let result = tool.execute(input, &make_ctx()).await.unwrap();
        assert!(result_text(&result).contains("total 1 entries"));
    }

    #[tokio::test]
    async fn write_without_target_defaults_to_unified_pool() {
        let tool = make_tool();
        let input = json!({
            "content": "project builds with rust 2024",
            "topic": "toolchain"
        });
        let result = tool.execute(input, &make_ctx()).await.unwrap();
        assert!(result_text(&result).contains("total 1 entries"));
    }

    #[tokio::test]
    async fn invalid_target_returns_error() {
        let tool = make_tool();
        let input = json!({
            "target": "invalid",
            "content": "x"
        });
        let err = tool.execute(input, &make_ctx()).await.unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput(_)));
    }
}
