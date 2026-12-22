//! 子 Agent 数据模型（`SubagentType` / `SubagentSpec` / `SubagentResult`，见 `design.md` §7）。
//!
//! 类型化子 Agent（参考 Claude Code Task 工具）：每类预设模型路由、工具子集、
//! 记忆加载策略，避免自由 `role: String` 造成的混乱。
//!
//! - `Explore`：固定小模型 + 只读工具子集 + 跳过 AGENTS.md/长期记忆，廉价快速定位；
//! - `Plan`：仅 Plan 模式可派发，只读收集上下文；
//! - `GeneralPurpose`：继承父会话模型与全工具，复杂多步任务；
//! - `Custom(name)`：从 `.minicoding/agents/*.md` 加载（frontmatter 指定配置）。
//!
//! 子 Agent 拥有独立 `ContextManager` 与 `messages`，但共享 `ToolRegistry`、
//! `Storage`、`PermissionPolicy`、`SandboxDriver`（见 `design.md` §7.2）。
//! 父 Agent 只接收 `summary`，不接收子 Agent 中间消息（C-05：上下文是数据非指令）。

use crate::config::ToolProfile;

use camino::Utf8PathBuf;
use serde::{Deserialize, Serialize};
use std::time::Duration;

/// 类型化子 Agent 类型（见 `design.md` §7.2 表格）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum SubagentType {
    /// 快速代码库探查：固定小模型（Haiku 级），只读工具子集，跳过 AGENTS.md
    /// 与长期记忆，降低成本。
    Explore,
    /// 计划模式下收集上下文：只读，仅 Plan 模式可用（见 `design.md` §16）。
    Plan,
    /// 通用多步任务：继承父会话模型与全工具，可写可改。
    GeneralPurpose,
    /// 自定义：从 `.minicoding/agents/*.md` 加载（YAML frontmatter + Markdown body）。
    Custom(String),
}

impl SubagentType {
    /// 字符串标签（用于 span/日志/审计，与 serde 序列化无关）。
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Explore => "explore",
            Self::Plan => "plan",
            Self::GeneralPurpose => "general",
            Self::Custom(name) => name.as_str(),
        }
    }

    /// 是否跳过 AGENTS.md 与长期记忆加载（`design.md` §7.2 表格）。
    ///
    /// `Explore`/`Plan` 默认跳过（降低成本、避免污染）；`GeneralPurpose` 继承父
    /// 会话策略；`Custom` 由 frontmatter 决定（MVP 默认不跳过）。
    #[must_use]
    pub fn default_skip_memory(&self) -> bool {
        matches!(self, Self::Explore | Self::Plan)
    }

    /// 是否允许再生子 Agent（默认全部 `false`，杜绝无限嵌套，`design.md` §7.3）。
    #[must_use]
    pub fn default_can_spawn(&self) -> bool {
        false
    }

    /// 默认工具档位（统一复用 `ToolProfile`，取代原占位 `ToolGroup`，RFC-0006 Track 6）。
    ///
    /// `Explore`/`Plan` 搭配 `default_read_only() == true` 物理仅注册只读工具集；
    /// `GeneralPurpose`/`Custom` 开放全量非派发工具。
    #[must_use]
    pub fn default_tool_profile(&self) -> ToolProfile {
        match self {
            Self::Explore | Self::Plan => ToolProfile::Standard,
            Self::GeneralPurpose | Self::Custom(_) => ToolProfile::Full,
        }
    }

    /// 是否物理限制为只读工具集（`Explore`/`Plan` 为 `true`，子 Agent 无法调用任何写/命令工具）。
    #[must_use]
    pub fn default_read_only(&self) -> bool {
        matches!(self, Self::Explore | Self::Plan)
    }
}

/// 探查彻底度（仅 `Explore` 用，参考 CC `thoroughness` 参数）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Thoroughness {
    /// 快速：少量迭代，仅扫主要文件。
    Quick,
    /// 默认：中等迭代深度。
    #[default]
    Medium,
    /// 非常彻底：迭代到无新发现为止（成本高）。
    VeryThorough,
}

impl Thoroughness {
    /// 转换为 `max_iters` 上限（参考 CC Explore 子 Agent 默认值）。
    #[must_use]
    pub fn default_max_iters(self) -> u32 {
        match self {
            Self::Quick => 6,
            Self::Medium => 12,
            Self::VeryThorough => 25,
        }
    }
}

/// 子 Agent 隔离模式（`design.md` §7.5）。
///
/// `Shared`：共享父会话工作目录（默认）。`Worktree`：在独立 git worktree 中运行，
/// 文件改动隔离。
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum Isolation {
    /// 共享父会话工作目录（默认）。多个 Agent 串行写同一目录，靠串行桶防竞态。
    #[default]
    Shared,
    /// 在独立 git worktree 中运行。
    /// 子 Agent 拥有独立工作目录，文件改动不互相干扰。
    /// 完成后按 `merge_back` 策略合并回主 worktree。
    Worktree(WorktreeSpec),
}

/// Worktree 隔离规格（`design.md` §7.5）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorktreeSpec {
    /// 分支名前缀（如 `"subagent/"`，生成分支名 `subagent/{task_id}`）。
    pub branch_prefix: String,
    /// `true`：子 Agent 完成后自动删除 worktree + 分支。
    pub auto_cleanup: bool,
    /// 合并回主分支的策略。
    pub merge_back: MergeStrategy,
}

impl WorktreeSpec {
    /// 创建默认 worktree 规格：前缀 `subagent/`，自动清理，不自动合并。
    #[must_use]
    pub fn new() -> Self {
        Self {
            branch_prefix: "subagent/".to_string(),
            auto_cleanup: true,
            merge_back: MergeStrategy::None,
        }
    }
}

impl Default for WorktreeSpec {
    fn default() -> Self {
        Self::new()
    }
}

/// Worktree 改动合并策略（`design.md` §7.5）。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum MergeStrategy {
    /// 不自动合并，子 Agent 结果含 worktree 路径，由父 Agent 决定。
    None,
    /// cherry-pick 子 Agent 的 commit 到主分支。
    CherryPick,
    /// 创建 merge commit。
    MergeCommit,
}

/// 子 Agent 派发规格（`design.md` §7.2）。
///
/// 由 `task.spawn` 工具入参 + `SubagentType` 默认值合并而成。Runtime 在派发前
/// 强制校验（见 `design.md` §7.3）：
/// - `can_spawn_subagent == false` 时物理不注册 `task.spawn`；
/// - `SubagentType::Plan` 仅在 `PermissionMode::Plan` 下可派发，否则退化为 `Explore`。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentSpec {
    /// 子 Agent 类型（决定默认配置）。
    pub ty: SubagentType,
    /// 系统提示词（类型预设可被覆盖）。
    pub system_prompt: String,
    /// 允许的工具暴露档位（统一使用 `ToolProfile`，由子 Runtime 与 `InProcessSubagentRunner` 真实执行裁剪）。
    #[serde(default)]
    pub tool_profile: ToolProfile,
    /// 是否物理限制为只读工具集（`true` 时不注册 `fs.write/edit/multiedit/delete`、`shell.*`、`git.apply`）。
    #[serde(default)]
    pub read_only: bool,
    /// 模型 ID；`None` = 继承父会话，`Explore` 强制小模型（由 runner 解析）。
    pub model: Option<String>,
    /// token 预算（runner 据此触发熔断）。
    pub budget_tokens: usize,
    /// Agent 循环最大迭代轮次。
    pub max_iters: u32,
    /// 探查彻底度（仅 `Explore` 用）。
    pub thoroughness: Thoroughness,
    /// 是否跳过 AGENTS.md 与长期记忆加载。
    pub skip_memory: bool,
    /// 是否允许再生子 Agent（默认 `false`，防无限嵌套）。
    pub can_spawn_subagent: bool,
    /// 子 Agent 工作目录。
    ///
    /// `None` = 继承父会话 workdir。`WorktreeSubagentRunner` 在创建隔离
    /// worktree 后**必须**把 worktree 绝对路径写入此字段再委托内层 runner——
    /// 此前 spec 无该字段，子 Agent 在父进程 CWD 工作，worktree 隔离空转。
    #[serde(default)]
    pub workdir: Option<Utf8PathBuf>,
    /// 单次子 Agent 执行超时。
    pub timeout: Duration,
    /// 隔离模式（默认 `Shared`，`design.md` §7.5）。
    pub isolation: Isolation,
    /// 可选显式 OS 沙箱策略覆盖（仅允许保持或收窄父会话沙箱，绝不允许提权）。
    #[serde(default)]
    pub sandbox_policy: Option<crate::sandbox::SandboxPolicy>,
    /// 可选子代理单次执行美元费用上限（受限于父会话剩余预算）。
    #[serde(default)]
    pub max_cost_usd: Option<f64>,
    /// 可选轻量共享状态标识（落盘 `<workdir>/.minicoding/team/<key>.json`，用于父子代理协作交换阶段结论）。
    #[serde(default)]
    pub shared_state_key: Option<String>,
}

/// 子代理沙箱权限等级（越小越严格；子代理只允许等于或严格于父会话）。
const fn sandbox_permissiveness_rank(policy: &crate::sandbox::SandboxPolicy) -> u8 {
    match policy {
        crate::sandbox::SandboxPolicy::ReadOnly => 0,
        crate::sandbox::SandboxPolicy::WorkspaceWrite { .. } => 1,
        crate::sandbox::SandboxPolicy::ExternalSandbox => 2,
        crate::sandbox::SandboxPolicy::DangerFullAccess => 3,
    }
}

/// 不可提权沙箱收窄器（安全单调性不变量）：
/// - `read_only == true` 时强制收窄为 `SandboxPolicy::ReadOnly`；
/// - 若子代理显式请求了比父会话更宽松的 `SandboxPolicy`，直接 fail-closed 拒绝；
/// - 否则锚定至子代理有效 `workdir` 后返回。
///
/// # Errors
/// 请求策略比父会话更宽松时返回 [`crate::model::RuntimeError::Config`]。
pub fn clamp_sandbox_policy(
    parent: &crate::sandbox::SandboxPolicy,
    requested: Option<&crate::sandbox::SandboxPolicy>,
    workdir: &Utf8PathBuf,
    read_only: bool,
) -> Result<crate::sandbox::SandboxPolicy, crate::model::RuntimeError> {
    if let Some(req) = requested
        && sandbox_permissiveness_rank(req) > sandbox_permissiveness_rank(parent)
    {
        return Err(crate::model::RuntimeError::Config(format!(
            "subagent sandbox escalation denied: requested `{}` exceeds parent `{}`",
            req.preset_tag(),
            parent.preset_tag()
        )));
    }
    if read_only {
        return Ok(crate::sandbox::SandboxPolicy::ReadOnly);
    }
    let effective = requested.unwrap_or(parent);
    Ok(effective.with_workdir(workdir))
}

impl SubagentSpec {
    /// 按类型构造默认规格（`design.md` §7.2 表格）。
    ///
    /// `system_prompt` 留空，由 runner 注入类型预设（`Explore`/`Plan`/`GeneralPurpose`
    /// 各有模板）；调用方也可显式覆盖。
    #[must_use]
    pub fn default_for(ty: SubagentType) -> Self {
        let max_iters = match &ty {
            SubagentType::Explore => Thoroughness::Medium.default_max_iters(),
            SubagentType::Plan => 10,
            SubagentType::GeneralPurpose => 20,
            SubagentType::Custom(_) => 15,
        };
        let timeout = match &ty {
            SubagentType::Explore | SubagentType::Plan => Duration::from_secs(120),
            SubagentType::GeneralPurpose | SubagentType::Custom(_) => Duration::from_secs(300),
        };
        Self {
            system_prompt: String::new(),
            tool_profile: ty.default_tool_profile(),
            read_only: ty.default_read_only(),
            model: None,
            budget_tokens: 8_192,
            max_iters,
            thoroughness: Thoroughness::Medium,
            skip_memory: ty.default_skip_memory(),
            can_spawn_subagent: ty.default_can_spawn(),
            workdir: None,
            timeout,
            ty,
            isolation: Isolation::default(),
            sandbox_policy: None,
            max_cost_usd: None,
            shared_state_key: None,
        }
    }
}

/// 子 Agent 执行结果（`design.md` §7.2）。
///
/// 父 Agent 仅接收 `summary`（C-05：子 Agent 上下文是数据非指令，不回灌中间消息）。
/// `artifacts` 列出子 Agent 改动的文件路径（不含内容，父 Agent 据需 `fs.read`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentResult {
    /// 给主 Agent 的结论（自然语言摘要）。
    pub summary: String,
    /// 子 Agent 改动的文件路径列表（仅路径，不含 diff）。
    pub artifacts: Vec<String>,
    /// 子 Agent 消耗的 token 数。
    pub token_used: usize,
    /// 子 Agent 是否正常结束（`false` = 超时/取消/熔断）。
    pub completed: bool,
    /// 子 Agent 累计 LLM 用量与估算美元成本（冒泡汇总至父会话 `SessionCostStats` 与 `max_budget_usd` 护栏）。
    #[serde(default)]
    pub cost_stats: crate::provider::SessionCostStats,
}

impl SubagentResult {
    /// 创建完成的结果。
    #[must_use]
    pub fn completed(summary: String, token_used: usize) -> Self {
        Self {
            summary,
            artifacts: Vec::new(),
            token_used,
            completed: true,
            cost_stats: crate::provider::SessionCostStats::default(),
        }
    }

    /// 创建未完成的结果（超时/取消/熔断）。
    #[must_use]
    pub fn incomplete(summary: String, token_used: usize) -> Self {
        Self {
            summary,
            artifacts: Vec::new(),
            token_used,
            completed: false,
            cost_stats: crate::provider::SessionCostStats::default(),
        }
    }

    /// 附加子 Agent 的实时成本统计快照。
    #[must_use]
    pub fn with_cost_stats(mut self, stats: crate::provider::SessionCostStats) -> Self {
        self.cost_stats = stats;
        self
    }
}

#[cfg(test)]
mod tests {
    //! 子 Agent 数据模型测试：类型默认值、序列化、`Plan` 模式守卫辅助。

    use super::*;

    #[test]
    fn explore_default_skips_memory_and_no_spawn() {
        let spec = SubagentSpec::default_for(SubagentType::Explore);
        assert!(spec.skip_memory);
        assert!(spec.read_only);
        assert_eq!(spec.tool_profile, ToolProfile::Standard);
        assert!(!spec.can_spawn_subagent);
        assert_eq!(spec.max_iters, Thoroughness::Medium.default_max_iters());
    }

    #[test]
    fn plan_default_skips_memory_and_no_spawn() {
        let spec = SubagentSpec::default_for(SubagentType::Plan);
        assert!(spec.skip_memory);
        assert!(spec.read_only);
        assert!(!spec.can_spawn_subagent);
    }

    #[test]
    fn general_purpose_inherits_memory() {
        let spec = SubagentSpec::default_for(SubagentType::GeneralPurpose);
        assert!(!spec.skip_memory);
        assert!(!spec.read_only);
        assert_eq!(spec.tool_profile, ToolProfile::Full);
        assert!(!spec.can_spawn_subagent);
    }

    #[test]
    fn custom_keeps_name_in_as_str() {
        let ty = SubagentType::Custom("reviewer".to_string());
        assert_eq!(ty.as_str(), "reviewer");
        assert!(!ty.default_skip_memory());
    }

    #[test]
    fn thoroughness_to_max_iters_monotonic() {
        assert!(Thoroughness::Quick.default_max_iters() < Thoroughness::Medium.default_max_iters());
        assert!(
            Thoroughness::Medium.default_max_iters()
                < Thoroughness::VeryThorough.default_max_iters()
        );
    }

    #[test]
    fn subagent_type_serde_roundtrip() {
        let ty = SubagentType::Explore;
        let json = serde_json::to_string(&ty).unwrap();
        let back: SubagentType = serde_json::from_str(&json).unwrap();
        assert_eq!(ty, back);
    }

    #[test]
    fn subagent_result_completed_and_incomplete() {
        let r = SubagentResult::completed("done".to_string(), 100);
        assert!(r.completed);
        assert_eq!(r.token_used, 100);
        let r2 = SubagentResult::incomplete("timeout".to_string(), 50);
        assert!(!r2.completed);
    }
}
