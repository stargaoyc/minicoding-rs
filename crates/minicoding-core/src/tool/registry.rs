//! `ToolRegistry`：工具注册与按 `side_effect` 调度。

use crate::model::{ToolCall, ToolError, ToolResult, ToolSchema};
use crate::tool::deferred::{ToolSearch, is_deferrable_tool};
use crate::tool::{Tool, ToolContext};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

/// 工具注册表。
///
/// 内部使用 `BTreeMap<String, Arc<dyn Tool>>` 保证 `schemas()` 按工具名字典序确定性输出，
/// 避免随机哈希遍历顺序破坏 Anthropic/OpenAI 的 prompt cache 前缀命中率。
/// 同时维护共享的纯值 `catalog` 与 `expanded_deferred` 集合，支撑按需展开延迟工具 Schema
/// （`tool.search`，RFC-0008 Track 1）且零 `Arc` 引用环。
#[derive(Clone)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
    catalog: Arc<RwLock<BTreeMap<String, ToolSchema>>>,
    expanded_deferred: Arc<RwLock<BTreeSet<String>>>,
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self {
            tools: BTreeMap::new(),
            catalog: Arc::new(RwLock::new(BTreeMap::new())),
            expanded_deferred: Arc::new(RwLock::new(BTreeSet::new())),
        }
    }
}

impl ToolRegistry {
    /// 创建空注册表。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册工具（同名覆盖）。
    ///
    /// `tool.name()` 是注册键与 dispatch 查找的唯一
    /// 事实源；`schema().name` 若与之不一致（第三方/MCP 工具声明漂移），LLM 会
    /// 按 schema 名字调用而 dispatch 按 name 查找——静默 `NotFound`。注册时校验
    /// 二者一致性并 warn（不拒绝：兼容 schema.name 为空的既有工具）。
    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.name().to_string();
        let schema_name = tool.schema().name.as_str();
        if !schema_name.is_empty() && schema_name != name {
            tracing::warn!(
                tool.name = %name,
                schema.name = schema_name,
                "Tool::name() 与 schema().name 不一致——LLM 将按 schema.name 调用，
                 dispatch 按 Tool::name() 查找，二者不一致会导致 NotFound；
                 schemas() 已统一改写为 Tool::name() 兜底"
            );
        }
        // 同名覆盖时记录告警，便于排查 MCP 刷新或扩展注册冲突。
        if self.tools.contains_key(&name) {
            tracing::warn!(
                tool.name = %name,
                "重复注册同名工具（覆盖旧实现）——MCP 刷新/扩展冲突排查入口"
            );
        }
        let mut normalized_schema = tool.schema().clone();
        normalized_schema.name.clone_from(&name);
        self.catalog
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(name.clone(), normalized_schema);
        self.tools.insert(name, tool);
    }

    /// 注册内置延迟工具展开元工具 `tool.search`（共享 `catalog` 与 `expanded_deferred`，零 `Arc` 环）。
    pub fn register_tool_search(&mut self) {
        let tool = Arc::new(ToolSearch::new(
            Arc::clone(&self.catalog),
            Arc::clone(&self.expanded_deferred),
        ));
        self.register(tool);
    }

    /// 显式展开指定延迟工具（供 `tool.search` 或调用方按需激活）。
    pub fn expand_deferred<'a>(&self, names: impl IntoIterator<Item = &'a str>) {
        let mut guard = self
            .expanded_deferred
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for name in names {
            if self.tools.contains_key(name) {
                guard.insert(name.to_string());
            }
        }
    }

    /// 按名查找。
    #[must_use]
    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    /// 所有已注册工具的 schema（供 LLM 调用参考）。
    ///
    /// schema 的 `name` 字段统一改写为 `Tool::name()`——保证 LLM
    /// 看到的工具名与 dispatch 查找键一致（单一事实源），消除双字段漂移导致
    /// 的"调用 `NotFound`"。
    #[must_use]
    pub fn schemas(&self) -> Vec<ToolSchema> {
        self.tools
            .values()
            .map(|t| {
                let mut schema = t.schema().clone();
                schema.name = t.name().to_string();
                schema
            })
            .collect()
    }

    /// 按 [`crate::config::ToolProfile`] 过滤向 LLM 下发的工具 schema（防工具集膨胀，RFC-0005 Track B）。
    ///
    /// - `Full`：返回全部已注册工具；
    /// - `Minimal`：仅暴露最高信噪比的 6 个核心编辑/检索/执行工具（若已注册）；
    /// - `Standard`：在 `Minimal` 基础上增加目录/查找/删除/Git/`repo.map`/`spill.read`/`task.*`/`plan.exit`；
    /// - 若注册表中无任何工具命中档位（如单元测试仅注册 mock 工具），自动回退返回全量以保证兼容性。
    #[must_use]
    pub fn schemas_for_profile(&self, profile: crate::config::ToolProfile) -> Vec<ToolSchema> {
        let all = self.schemas();
        if matches!(profile, crate::config::ToolProfile::Full) {
            return all;
        }
        let filtered: Vec<ToolSchema> = all
            .iter()
            .filter(|s| tool_allowed_in_profile(&s.name, profile))
            .cloned()
            .collect();
        if filtered.is_empty() { all } else { filtered }
    }

    /// 按 [`crate::config::ToolProfile`] 与按需延迟加载开关生成向 LLM 下发的工具 Schema 列表。
    ///
    /// 当 `deferred_tools == true`、`profile == ToolProfile::Full` 且注册表已启用 `tool.search` 时：
    /// 仅下发核心高频工具、`tool.search` 与已被展开的延迟工具，将其余低频/外部工具留待按需展开；
    /// 否则退化为 [`Self::schemas_for_profile`]。
    #[must_use]
    pub fn schemas_for_request(
        &self,
        profile: crate::config::ToolProfile,
        deferred_tools: bool,
    ) -> Vec<ToolSchema> {
        if !deferred_tools
            || !matches!(profile, crate::config::ToolProfile::Full)
            || !self.tools.contains_key("tool.search")
        {
            return self.schemas_for_profile(profile);
        }
        let expanded = self
            .expanded_deferred
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let all = self.schemas();
        let active: Vec<ToolSchema> = all
            .iter()
            .filter(|s| !is_deferrable_tool(&s.name) || expanded.contains(&s.name))
            .cloned()
            .collect();
        if active.is_empty() { all } else { active }
    }

    /// 返回当前尚未展开的延迟工具名称列表（按字典序稳定输出，供 `ToolSummaryContributor` 轻量索引提示）。
    #[must_use]
    pub fn deferred_tool_names(
        &self,
        profile: crate::config::ToolProfile,
        deferred_tools: bool,
    ) -> Vec<String> {
        if !deferred_tools
            || !matches!(profile, crate::config::ToolProfile::Full)
            || !self.tools.contains_key("tool.search")
        {
            return Vec::new();
        }
        let expanded = self
            .expanded_deferred
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.tools
            .keys()
            .filter(|name| is_deferrable_tool(name) && !expanded.contains(*name))
            .cloned()
            .collect()
    }

    /// 派发工具调用。
    ///
    /// M1 简化：不包含权限检查与沙箱应用（M2 接入 `PermissionPolicy`/`SandboxDriver`）。
    ///
    /// **C-07 超时兜底**：以 `ctx.timeout` 为单工具调用硬上限统一包装。
    /// 自律工具（如 `shell.run` 内部 clamp + 进程组终止）自身的超时 ≤ `ctx.timeout`，
    /// 先行优雅终止不受影响；`ctx.timeout` 为零视为不限制（测试用）。
    ///
    /// # Errors
    /// 工具未注册时返回 `ToolError::NotFound`；工具执行失败或超时时返回对应
    /// `ToolError`（超时为 `ToolError::Timeout`）。
    pub async fn dispatch(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        let tool = self
            .tools
            .get(&call.name)
            .ok_or_else(|| ToolError::NotFound(call.name.clone()))?;
        if ctx.timeout.is_zero() {
            return tool.execute(call.input.clone(), ctx).await;
        }
        match tokio::time::timeout(ctx.timeout, tool.execute(call.input.clone(), ctx)).await {
            Ok(result) => result,
            Err(_) => Err(ToolError::Timeout(ctx.timeout)),
        }
    }

    /// 已注册工具数。
    #[must_use]
    pub fn len(&self) -> usize {
        self.tools.len()
    }

    /// 是否为空。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }
}

/// 判断工具名是否属于指定的 [`crate::config::ToolProfile`] 暴露面。
#[must_use]
pub fn tool_allowed_in_profile(name: &str, profile: crate::config::ToolProfile) -> bool {
    const MINIMAL_TOOLS: &[&str] = &[
        "fs.read",
        "fs.edit",
        "fs.multiedit",
        "fs.write",
        "fs.grep",
        "shell.run",
    ];
    const STANDARD_EXTRA_TOOLS: &[&str] = &[
        "fs.list",
        "fs.glob",
        "fs.delete",
        "git.diff",
        "git.apply",
        "repo.map",
        "repo.symbol",
        "spill.read",
        "plan.exit",
        "task.create",
        "task.update",
        "task.list",
        "task.spawn",
        "skill.list",
        "skill.read",
        "progress.update",
        "tool.search",
    ];
    match profile {
        crate::config::ToolProfile::Full => true,
        crate::config::ToolProfile::Minimal => MINIMAL_TOOLS.contains(&name),
        crate::config::ToolProfile::Standard => {
            MINIMAL_TOOLS.contains(&name) || STANDARD_EXTRA_TOOLS.contains(&name)
        }
    }
}

impl std::fmt::Debug for ToolRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolRegistry")
            .field("count", &self.tools.len())
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use crate::model::ToolResult;

    /// 测试工具：`name()` 与 `schema().name` 不一致（模拟第三方/MCP 工具漂移）。
    struct DriftingTool {
        schema: ToolSchema,
    }

    impl DriftingTool {
        fn new() -> Self {
            // 注意：schema.name 故意写错为 "fs.write"
            Self {
                schema: ToolSchema {
                    name: "fs.write".to_owned(),
                    description: "test".to_owned(),
                    input_schema: serde_json::json!({"type": "object"}),
                },
            }
        }
    }

    impl Tool for DriftingTool {
        fn name(&self) -> &str {
            "fs.read"
        }
        fn schema(&self) -> &ToolSchema {
            &self.schema
        }
        fn side_effect(&self) -> crate::model::SideEffect {
            crate::model::SideEffect::None
        }
        fn execute(
            &self,
            _params: serde_json::Value,
            _ctx: &crate::tool::ToolContext,
        ) -> crate::provider::BoxFuture<'_, Result<ToolResult, ToolError>> {
            Box::pin(async { Ok(ToolResult::ok_text("ok".to_string())) })
        }
    }

    #[test]
    fn schemas_uses_tool_name_as_single_source_of_truth() {
        // schema.name 与 Tool::name() 不一致时，schemas() 必须以
        // Tool::name() 为准——LLM 按 schema.name 调用、dispatch 按 name 查找，
        // 二者不一致会导致静默 `NotFound`。
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(DriftingTool::new()));
        let schemas = reg.schemas();
        assert_eq!(schemas.len(), 1);
        assert_eq!(
            schemas[0].name, "fs.read",
            "schemas() 应以 Tool::name() 改写 schema.name"
        );
        // dispatch 按 Tool::name() 可命中
        let call = ToolCall {
            id: "c1".into(),
            name: "fs.read".into(),
            input: serde_json::json!({}),
        };
        let ctx = ToolContext::new("/tmp".into(), "t".into());
        let rt = tokio::runtime::Runtime::new().unwrap();
        let r = rt.block_on(reg.dispatch(&call, &ctx));
        assert!(r.is_ok(), "按 Tool::name() 查找应命中");
    }

    #[test]
    fn schemas_for_profile_filters_minimal_and_standard() {
        assert!(tool_allowed_in_profile(
            "fs.edit",
            crate::config::ToolProfile::Minimal
        ));
        assert!(!tool_allowed_in_profile(
            "web.fetch",
            crate::config::ToolProfile::Minimal
        ));
        assert!(tool_allowed_in_profile(
            "repo.map",
            crate::config::ToolProfile::Standard
        ));
        assert!(!tool_allowed_in_profile(
            "mcp__gh__issues",
            crate::config::ToolProfile::Standard
        ));
        assert!(tool_allowed_in_profile(
            "mcp__gh__issues",
            crate::config::ToolProfile::Full
        ));
    }
}
