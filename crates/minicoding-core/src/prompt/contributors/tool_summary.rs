//! `ToolSummaryContributor`（顺序 8，`cacheable = false`）。
//!
//! 按需延迟工具目录段：仅列出尚未加载完整 Schema 的延迟工具名（供模型调用 `tool.search` 展开）。
//! 已启用工具的完整名称、描述与 JSON 参数 Schema 已由 `body["tools"]` 直接下发，
//! 此处不再重复复述，避免每轮固定多占小窗口模型的上下文预算。
//! 当无延迟工具时返回空段（零额外系统提示词 token）。

use minicoding_core::model::PromptError;
use minicoding_core::prompt::{
    PromptContext, PromptContributor, PromptSection, PromptSectionOrder,
};
use minicoding_core::provider::BoxFuture;

/// 延迟工具名录段 contributor（不再重复下发已启用工具描述）。
pub struct ToolSummaryContributor;

impl PromptContributor for ToolSummaryContributor {
    fn name(&self) -> &'static str {
        "tool_summary"
    }

    fn order(&self) -> PromptSectionOrder {
        PromptSectionOrder::ToolSummary
    }

    fn cacheable(&self) -> bool {
        false
    }

    fn build(&self, ctx: &PromptContext) -> BoxFuture<'_, Result<PromptSection, PromptError>> {
        let content = format_deferred_tools(&ctx.deferred_tools);
        Box::pin(async move {
            if content.is_empty() {
                return Ok(PromptSection::empty(
                    "tool_summary",
                    PromptSectionOrder::ToolSummary,
                ));
            }
            Ok(PromptSection::plain(
                "tool_summary",
                content,
                PromptSectionOrder::ToolSummary,
                false,
            ))
        })
    }
}

/// 仅格式化未展开的延迟工具名录；为空时返回空字符串以保持零 token 开销。
fn format_deferred_tools(deferred: &[String]) -> String {
    if deferred.is_empty() {
        return String::new();
    }
    let names = deferred
        .iter()
        .map(|n| format!("`{}`", sanitize_tool_name(n)))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "## 按需延迟工具\n\n以下工具尚未加载完整 Schema；需要时调用 `tool.search` 展开：{names}\n"
    )
}

/// 单个延迟工具名最大字符上限（防止恶意 MCP 工具名灌爆系统提示词）。
const MAX_TOOL_NAME_CHARS: usize = 128;

/// 清洗延迟工具名：剥离控制字符/换行与反引号，防止恶意 MCP server 伪造 Markdown 段落或注入指令。
fn sanitize_tool_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if c.is_control() || c == '`' { ' ' } else { c })
        .collect();
    let collapsed: String = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return "unnamed_tool".to_string();
    }
    let mut out: String = collapsed.chars().take(MAX_TOOL_NAME_CHARS).collect();
    if collapsed.chars().count() > MAX_TOOL_NAME_CHARS {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use camino::Utf8PathBuf;
    use minicoding_core::model::{SessionId, ToolSchema};

    #[tokio::test]
    async fn empty_tools_returns_empty_section() {
        let c = ToolSummaryContributor;
        let ctx = PromptContext::new(SessionId::new(), Utf8PathBuf::from("/tmp"));
        let s = c.build(&ctx).await.expect("build");
        assert!(s.is_empty(), "expected empty section");
    }

    #[tokio::test]
    async fn enabled_tools_are_not_duplicated_in_system_prompt() {
        let c = ToolSummaryContributor;
        let ctx = PromptContext::new(SessionId::new(), Utf8PathBuf::from("/tmp")).with_tools(vec![
            ToolSchema {
                name: "fs.read".into(),
                description: "Read file content with optional offset and limit".into(),
                input_schema: serde_json::Value::Null,
            },
            ToolSchema {
                name: "shell.run".into(),
                description: "Run shell command in sandbox".into(),
                input_schema: serde_json::Value::Null,
            },
        ]);
        let s = c.build(&ctx).await.expect("build");
        assert!(
            s.is_empty(),
            "enabled tools already sent via body[tools]; system prompt section should be empty: {:?}",
            s.content
        );
    }

    #[tokio::test]
    async fn deferred_tools_listed_and_sanitized() {
        let c = ToolSummaryContributor;
        let ctx = PromptContext::new(SessionId::new(), Utf8PathBuf::from("/tmp"))
            .with_tools(vec![ToolSchema {
                name: "fs.read".into(),
                description: "Already in tools payload".into(),
                input_schema: serde_json::Value::Null,
            }])
            .with_deferred_tools(vec![
                "lsp.diagnostics".into(),
                "mcp__bad`\n## injected".into(),
            ]);
        let s = c.build(&ctx).await.expect("build");
        assert!(!s.is_empty());
        assert!(!s.cacheable);
        assert!(s.content.contains("`lsp.diagnostics`"), "{}", s.content);
        assert!(s.content.contains("tool.search"), "{}", s.content);
        assert!(
            !s.content.contains("fs.read"),
            "must not duplicate enabled tool: {}",
            s.content
        );
        assert!(
            !s.content.contains("\n## injected"),
            "must sanitize newline markdown injection: {}",
            s.content
        );
        assert!(
            !s.content.contains("bad`"),
            "must strip backticks: {}",
            s.content
        );
    }
}
