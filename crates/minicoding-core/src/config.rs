//! 配置加载与合并（单一 user 级文件：`MINICODING_HOME/config.toml`；project 层
//! 分层加载为规划项，见 `roadmap.md`）。
//!
//! 运行期优先级：CLI 参数 > 环境变量 > config.toml > 内置默认（env/flag 叠加在
//! `load_config` 结果之上，由 frontend 完成）。
//! 支持 `env:VAR_NAME` / `env:VAR:-fallback` 环境变量语法（见 `tech-stack.md` §12）。
//! 支持 last-known-good 回退（解析失败时用上次成功的配置，见 `design.md` §12）。

use crate::hooks::OnHookError;
use crate::model::RuntimeError;
use crate::paths;
use serde::{Deserialize, Serialize};

pub mod watcher;
pub use watcher::ConfigWatcher;

/// Runtime 配置（分层加载）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimeConfig {
    /// 配置修订号（防陈旧写：`save_provider_config` 原子自增，写前比对）。
    ///
    /// wire 兼容：旧配置无此字段，反序列化默认 0。
    pub revision: u64,
    pub provider: ProviderConfig,
    pub context: ContextConfig,
    pub tools: ToolsConfig,
    pub storage: StorageConfig,
    pub hooks: HooksConfig,
    /// 完成前自动验证门配置（Verification Gate，RFC-0003 Stage 6）。
    pub verify: VerifyConfig,
}

/// 完成前自动验证门配置（`[verify]`）。
///
/// 配置 `command` 后，Agent 即将宣告 `EndTurn` 前会在现有 OS 沙箱内自动执行校验命令
/// （例如 `cargo check && cargo test --lib`）；若失败则将截断输出回灌 Agent Loop 自修，
/// 直至通过或达到 `max_retries` 上限。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VerifyConfig {
    /// 可选校验命令（经 Shell AST 黑名单 + OS 沙箱执行）。
    pub command: Option<String>,
    /// 单轮最多自动验证重试次数（默认 3）。
    pub max_retries: u32,
    /// 单次校验命令超时秒数（默认 120）。
    pub timeout_sec: u64,
    /// 启用独立上下文只读 Code Review Sensor（在任务结束后独立审查 `git diff`，默认 `false`，RFC-0004 Track 3）。
    #[serde(default)]
    pub review_diff: bool,
}

impl Default for VerifyConfig {
    fn default() -> Self {
        Self {
            command: None,
            max_retries: 3,
            timeout_sec: 120,
            review_diff: false,
        }
    }
}

/// 角色化多模型路由分类（RFC-0003 Stage 6）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelRole {
    #[default]
    Default,
    Planner,
    FastSearch,
    Summarizer,
    Reviewer,
}

/// LLM provider 配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderConfig {
    pub default: String,
    /// 自定义 provider 显示名（用于日志/metrics/UI，不影响协议分派）。
    ///
    /// 未设置（`None`）时回退到 `default`（如 `"openai"`/`"anthropic"`/`"ollama"`）。
    /// 设置后允许用户为 `OpenAI` 兼容 API（`DeepSeek`/`Moonshot`/`vLLM` 等）指定可读名称，
    /// 如 `name = "deepseek"` → 日志显示 `provider=deepseek` 而非 `provider=openai`。
    pub name: Option<String>,
    pub api_base: String,
    /// API key，支持 `env:VAR_NAME` / `env:VAR:-fallback` 语法。
    pub api_key: String,
    pub model: String,
    pub timeout_sec: u64,
    pub max_retries: u32,
    /// 独立小 LLM 配置（摘要/compact/memory 提取用，见 `design.md` §3.8、`modules.md` §10.3）。
    ///
    /// 未设置（`None`）时与主 provider 相同；设置后可配更便宜模型降本。
    /// `api_base`/`api_key` 为 `None` 时继承主 provider。
    pub small: Option<SmallProviderConfig>,
    /// 有序备选故障转移 provider 列表（`[[provider.fallbacks]]`，RFC-0004 Track 1）。
    ///
    /// 主模型遭遇 429 限流 / 5xx / 网络或超时故障时自动按序故障转移并置入冷却窗口。
    #[serde(default)]
    pub fallbacks: Vec<FallbackProviderConfig>,
    /// 角色化多模型路由配置（`[provider.roles.<role>]`，RFC-0005 Track B）。
    ///
    /// 支持为 `summarizer` / `fast_search` / `planner` / `reviewer` 绑定专用低成本或强推理模型；
    /// 未配置的角色自动回退至主 provider。
    #[serde(default)]
    pub roles: std::collections::HashMap<ModelRole, RoleProviderConfig>,
    /// 显式覆盖当前模型的多模态视觉能力判定（`None` = 按内置模型目录自动推导；
    /// 设为 `Some(true)` 可让自定义 `OpenAI` 兼容网关模型如 `agnes-3.0-flash`/`qwen3-vl` 透传图片附件）。
    #[serde(default)]
    pub supports_vision: Option<bool>,
}

/// 单个故障转移或角色化备选 provider 配置（`[[provider.fallbacks]]` / `[provider.roles.*]`）。
///
/// 仅 `model` 必填；`kind`/`api_base`/`api_key` 缺省时继承主 `[provider]` 配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FallbackProviderConfig {
    /// 可选协议类型（`openai` / `openai-responses` / `anthropic` / `ollama`；`None` 继承主 provider）。
    pub kind: Option<String>,
    /// 可选自定义显示名（用于日志/指标区分）。
    pub name: Option<String>,
    /// API base URL（`None` 继承主 provider）。
    pub api_base: Option<String>,
    /// API key，支持 `env:VAR_NAME` 引用（`None` 继承主 provider）。
    pub api_key: Option<String>,
    /// 备选模型名称。
    pub model: String,
}

/// 角色化模型路由条目配置别名（与 [`FallbackProviderConfig`] 同构）。
pub type RoleProviderConfig = FallbackProviderConfig;

/// 小 LLM 配置（`[provider.small]`，M2）。
///
/// 仅 `model` 必填；`api_base`/`api_key` 为 `None` 时继承主 `[provider]` 配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmallProviderConfig {
    /// 小模型名称（如 `gpt-4o-mini`）。
    pub model: String,
    /// API base URL（`None` → 继承主 provider）。
    pub api_base: Option<String>,
    /// API key（`None` → 继承主 provider）。
    pub api_key: Option<String>,
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            default: "openai".into(),
            name: None,
            api_base: "https://api.openai.com/v1".into(),
            api_key: String::new(),
            model: "gpt-4o-mini".into(),
            timeout_sec: 120,
            max_retries: 3,
            small: None,
            fallbacks: Vec::new(),
            roles: std::collections::HashMap::new(),
            supports_vision: None,
        }
    }
}

/// 上下文配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ContextConfig {
    pub budget_ratio: f32,
    pub max_tool_iters: u32,
    pub turn_timeout_sec: u64,
    /// 是否启用压缩管道（默认 `true`）。
    ///
    /// `false` 时 `build_chat_request` 跳过压缩直通（见 `docs/design.md` §3.3、
    /// AGENTS.md C-18 上下文经济软约束）。配置项 `[context] compress = false`。
    pub compress: bool,
    /// C-08：预测性压缩（默认 `false`）。
    ///
    /// `true` 时根据历史 turn token 增长估算，在超出窗口前提前 compact，
    /// 与反应式 compact 互补（见 `design.md` §3.9）。
    pub predictive_compact_enabled: bool,
    /// C-08：预测性压缩的基线增长量（默认 `15000` tokens）。
    ///
    /// 当历史增长数据不足时使用此基线估算下一 turn 的 token 增长。
    pub predictive_baseline_growth_tokens: usize,
    /// C-09：post-compact 后重新注入最近读过的文件数量上限（默认 `5`）。
    ///
    /// 压缩后从历史提取最近 read 过的文件路径，按预算截断重新注入，
    /// 避免模型重新 read（见 `design.md` §3.10）。
    pub post_compact_max_files: usize,
    /// C-09：post-compact 重新注入的 token 预算（默认 `50000`）。
    pub post_compact_token_budget: usize,
    /// C-09：post-compact 单文件最大 token 数（默认 `5000`）。
    pub post_compact_max_tokens_per_file: usize,
    /// 压缩熔断"中止本轮"阈值（默认 3）。
    pub compress_breaker_fail_threshold: usize,
    /// 压缩熔断"强制 TurnEnd"阈值（默认 5）。
    pub compress_breaker_force_end_threshold: usize,
    /// 压缩 Thrash 判定阈值（默认 2）。
    pub compress_breaker_thrash_threshold: usize,
    /// 熔断后半开冷却窗口秒数（默认 60；0 = 永不放行）。
    pub compress_breaker_cooldown_sec: u64,
    /// L2 摘要选取比例（默认 0.5）。
    pub summarize_ratio: f64,
    /// 单次摘要最大 token 数（默认 1024）。
    pub summarize_max_tokens: usize,
    /// L2 摘要 LLM 调用超时秒数（默认 30）。
    pub summarize_timeout_secs: u64,
    /// 单会话最大美元费用预算上限（`None` = 无硬上限；超限时 fail-closed 终止新推理步，RFC-0004 Track 2）。
    #[serde(default)]
    pub max_budget_usd: Option<f64>,
    /// 轻量级消息数软压缩阈值（默认 `80`，`0` = 关闭）：当历史消息数达到该阈值且距上次微压缩新增 ≥24 条时，
    /// 仅执行零 LLM 开销的 L1 旧工具观察折叠（保护最近尾部与 Prompt Cache 滞回间隔），防止长多步工具链在未达总 token 阈值前打爆上游 TPM/RPM 限流。
    #[serde(default = "default_soft_compact_messages")]
    pub soft_compact_messages: usize,
}

const fn default_soft_compact_messages() -> usize {
    80
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            budget_ratio: 0.85,
            max_tool_iters: 50,
            turn_timeout_sec: 600,
            compress: true,
            predictive_compact_enabled: false,
            predictive_baseline_growth_tokens: 15_000,
            post_compact_max_files: 5,
            post_compact_token_budget: 50_000,
            post_compact_max_tokens_per_file: 5_000,
            compress_breaker_fail_threshold: 3,
            compress_breaker_force_end_threshold: 5,
            compress_breaker_thrash_threshold: 2,
            compress_breaker_cooldown_sec: 60,
            summarize_ratio: 0.5,
            summarize_max_tokens: 1024,
            summarize_timeout_secs: 30,
            max_budget_usd: None,
            soft_compact_messages: default_soft_compact_messages(),
        }
    }
}

/// 工具暴露档位（反工具膨胀动态裁剪，RFC-0005 Track B）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolProfile {
    /// 极简高信噪比 6 工具集（`fs.read`/`fs.edit`/`fs.multiedit`/`fs.write`/`fs.grep`/`shell.run`）。
    Minimal,
    /// 标准开发工具集（在 `Minimal` 基础上增加目录/搜索/Git/RepoMap/Spill/Task/Plan）。
    Standard,
    /// 全量已注册工具（含 Web / LSP / MCP，默认向后兼容）。
    #[default]
    Full,
}

/// 工具配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolsConfig {
    pub enabled_groups: Vec<String>,
    pub fs_max_read_bytes: usize,
    pub shell_timeout_sec: u64,
    pub shell_max_output_bytes: usize,
    /// 重复工具调用升级阈值：单工具指纹连续命中 `thresholds[i]` 轮时向下一请求
    /// system 头部注入软提醒；末级阈值（默认 `[3, 5, 8]` 中的 8）作为硬停止阈值。
    /// 空数组表示关闭软提醒，硬停止回退为 3 轮。
    #[serde(default = "default_repeat_thresholds")]
    pub repeat_guard_thresholds: Vec<u32>,
    /// 只读工具并行度：`0` = 串行顺序执行，`>0` = 至多 N 个并发。
    ///
    /// 只读工具（`SideEffect::None`）无副作用，并行安全；副作用工具始终串行
    /// （C-01 权限检查不可并发竞态）。turn 边界热更新白名单字段之一
    /// （见 `tech-stack.md` §13 决策记录）。
    #[serde(default = "default_parallel_reads")]
    pub parallel_reads: u32,
    /// 是否允许隔离子 Agent Worktree 执行 `.minicoding/worktree-setup.{sh,ps1}` 钩子（默认 `false`，fail-closed）。
    #[serde(default)]
    pub allow_worktree_setup_hook: bool,
    /// 下发给 LLM 的工具暴露档位（`minimal` / `standard` / `full`，默认 `full`）。
    #[serde(default)]
    pub profile: ToolProfile,
    /// 按需展开低频/外部工具 Schema（Deferred Tool Loading，RFC-0008 Track 1，默认 `true`）。
    ///
    /// 在 `ToolProfile::Full` 下首轮仅下发核心高频工具与 `tool.search`，将 `web.*`/`lsp.*`/
    /// `shell.background/output/kill`/`memory.write`/`ui.ask`/`mcp__*` 压缩为单行名称目录，
    /// 模型按需调用 `tool.search` 即刻展开完整 JSON Schema；设为 `false` 恢复全量首轮下发。
    #[serde(default = "default_deferred_tools")]
    pub deferred_tools: bool,
}

fn default_repeat_thresholds() -> Vec<u32> {
    vec![3, 5, 8]
}

fn default_parallel_reads() -> u32 {
    8
}

fn default_deferred_tools() -> bool {
    true
}

impl Default for ToolsConfig {
    fn default() -> Self {
        Self {
            enabled_groups: vec!["core".into(), "fs".into()],
            fs_max_read_bytes: 1024 * 1024,
            shell_timeout_sec: 120,
            shell_max_output_bytes: 1024 * 1024,
            repeat_guard_thresholds: default_repeat_thresholds(),
            parallel_reads: default_parallel_reads(),
            allow_worktree_setup_hook: false,
            profile: ToolProfile::Full,
            deferred_tools: default_deferred_tools(),
        }
    }
}

/// 存储后端类型（`[storage] backend = "jsonl" | "sqlite"`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StorageBackend {
    /// 单库 SQLite WAL + FTS5 存储（默认后端，支持单事务 Outbox 与零锁冲突并发）。
    #[default]
    Sqlite,
    /// 传统 JSONL 多文件存储（降级为历史只读迁移导入 / 导出与无 sqlite 编译兜底）。
    Jsonl,
}

/// 存储配置。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageConfig {
    pub dir: String,
    /// 存储后端（默认 `sqlite` 使用 `~/.minicoding/state.db`；`jsonl` 仅用于兼容迁移或无 sqlite 构建）。
    pub backend: StorageBackend,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            dir: "~/.minicoding/sessions".into(),
            backend: StorageBackend::Sqlite,
        }
    }
}

/// Hooks 配置（`[hooks]`，见 `hooks.md` §6）。
///
/// 顶层 `[hooks]` 配置全局 `on_hook_error` 与 `default_timeout_sec`；
/// 各事件以 `[[hooks.<EventName>]]` 数组声明，每项为一个外部脚本 Hook。
///
/// ```toml
/// [hooks]
/// on_hook_error = "continue"
/// default_timeout_sec = 30
///
/// [[hooks.PreToolUse]]
/// matcher = "fs.write"
/// command = "prettier --write ${TOOL_INPUT_PATH}"
/// timeout_sec = 10
/// ```
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HooksConfig {
    /// Hook 错误策略（默认 `continue`，见 `hooks.md` §6）。
    pub on_hook_error: OnHookError,
    /// 默认单 Hook 超时秒数（可被单个 Hook `timeout_sec` 覆盖）。
    pub default_timeout_sec: u64,
    /// `SessionStart` Hooks。
    #[serde(rename = "SessionStart")]
    pub session_start: Vec<HookEntry>,
    /// `UserPromptSubmit` Hooks。
    #[serde(rename = "UserPromptSubmit")]
    pub user_prompt_submit: Vec<HookEntry>,
    /// `PreToolUse` Hooks。
    #[serde(rename = "PreToolUse")]
    pub pre_tool_use: Vec<HookEntry>,
    /// `PostToolUse` Hooks。
    #[serde(rename = "PostToolUse")]
    pub post_tool_use: Vec<HookEntry>,
    /// `PostToolUseFailure` Hooks。
    #[serde(rename = "PostToolUseFailure")]
    pub post_tool_use_failure: Vec<HookEntry>,
    /// `PreCompact` Hooks。
    #[serde(rename = "PreCompact")]
    pub pre_compact: Vec<HookEntry>,
    /// `PostCompact` Hooks。
    #[serde(rename = "PostCompact")]
    pub post_compact: Vec<HookEntry>,
    /// `Stop` Hooks。
    #[serde(rename = "Stop")]
    pub stop: Vec<HookEntry>,
    /// `SubagentStop` Hooks。
    #[serde(rename = "SubagentStop")]
    pub subagent_stop: Vec<HookEntry>,
    /// `PermissionRequest` Hooks。
    #[serde(rename = "PermissionRequest")]
    pub permission_request: Vec<HookEntry>,
}

impl Default for HooksConfig {
    fn default() -> Self {
        Self {
            on_hook_error: OnHookError::Continue,
            default_timeout_sec: 30,
            session_start: Vec::new(),
            user_prompt_submit: Vec::new(),
            pre_tool_use: Vec::new(),
            post_tool_use: Vec::new(),
            post_tool_use_failure: Vec::new(),
            pre_compact: Vec::new(),
            post_compact: Vec::new(),
            stop: Vec::new(),
            subagent_stop: Vec::new(),
            permission_request: Vec::new(),
        }
    }
}

impl HooksConfig {
    /// 统计配置中声明的 Hook 总数（诊断/`doctor` 用）。
    #[must_use]
    pub fn total_count(&self) -> usize {
        self.session_start.len()
            + self.user_prompt_submit.len()
            + self.pre_tool_use.len()
            + self.post_tool_use.len()
            + self.post_tool_use_failure.len()
            + self.pre_compact.len()
            + self.post_compact.len()
            + self.stop.len()
            + self.subagent_stop.len()
            + self.permission_request.len()
    }
}

/// 单个外部脚本 Hook 的配置（`[[hooks.<EventName>]]`，见 `hooks.md` §6）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HookEntry {
    /// 工具名 glob（`|` 分隔、`*` 通配），`None` = 所有工具。
    ///
    /// 仅对工具相关事件（`PreToolUse`/`PostToolUse`/`PostToolUseFailure`/
    /// `PermissionRequest`）有效；其他事件忽略此字段。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matcher: Option<String>,
    /// 命令模板，支持 `${TOOL_INPUT_<KEY>}` 占位符（按工具 input 字段展开，
    /// 经 shell 转义防注入，见 `hooks.md` §6）。
    pub command: String,
    /// 单 Hook 超时秒数（`None` → 用 `[hooks] default_timeout_sec`）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_sec: Option<u64>,
}

/// 解析 `env:VAR_NAME` 或 `env:VAR:-fallback` 语法。
/// 返回解析后的值；若变量缺失且无 fallback，返回 `None`。
fn resolve_env_syntax(s: &str) -> Option<String> {
    if let Some(rest) = s.strip_prefix("env:") {
        // env:VAR:-fallback
        if let Some((var, fallback)) = rest.split_once(":-") {
            return Some(std::env::var(var).unwrap_or_else(|_| fallback.to_string()));
        }
        // env:VAR_NAME
        return std::env::var(rest).ok();
    }
    // 兼容 ${VAR_NAME} 语法（MCP env 段）
    if let Some(rest) = s.strip_prefix("${").and_then(|r| r.strip_suffix('}')) {
        return std::env::var(rest).ok();
    }
    Some(s.to_string())
}

/// 解析配置中所有 `env:` 语法的字段。
pub fn resolve_env_vars(config: &mut RuntimeConfig) {
    if let Some(key) = resolve_env_syntax(&config.provider.api_key) {
        config.provider.api_key = key;
    }
    if let Some(base) = resolve_env_syntax(&config.provider.api_base) {
        config.provider.api_base = base;
    }
    if let Some(small) = &mut config.provider.small {
        if let Some(key) = small.api_key.as_deref().and_then(resolve_env_syntax) {
            small.api_key = Some(key);
        }
        if let Some(base) = small.api_base.as_deref().and_then(resolve_env_syntax) {
            small.api_base = Some(base);
        }
    }
    for fb in &mut config.provider.fallbacks {
        if let Some(key) = fb.api_key.as_deref().and_then(resolve_env_syntax) {
            fb.api_key = Some(key);
        }
        if let Some(base) = fb.api_base.as_deref().and_then(resolve_env_syntax) {
            fb.api_base = Some(base);
        }
    }
    for role_cfg in config.provider.roles.values_mut() {
        if let Some(key) = role_cfg.api_key.as_deref().and_then(resolve_env_syntax) {
            role_cfg.api_key = Some(key);
        }
        if let Some(base) = role_cfg.api_base.as_deref().and_then(resolve_env_syntax) {
            role_cfg.api_base = Some(base);
        }
    }
}

/// 加载配置（分层：config.toml > last-known-good > 默认）。
///
/// 解析成功时原子写入 last-known-good；失败时回退。
/// **（C-04）**：LKG 以**解析前**快照落盘——保留 `env:VAR` 引用原文（回退时可
/// 重新解析，凭证不断供），剥离字面明文 key（真实凭证不复制到第二处磁盘文件）；
/// 文件以 0600 权限写入。
///
/// # Errors
/// 仅当配置文件存在但解析失败 **且** last-known-good 也不可用时返回错误。
pub fn load_config() -> Result<RuntimeConfig, RuntimeError> {
    // 错误类型收敛为 `RuntimeError::Config`——
    // 库 crate 边界不再返回裸 `String`（AGENTS §2.3 thiserror 约定）。
    let config_path = paths::config_path().map_err(|e| RuntimeError::Config(e.to_string()))?;

    if config_path.exists() {
        let raw = std::fs::read_to_string(&config_path)
            .map_err(|e| RuntimeError::Config(e.to_string()))?;
        match toml::from_str::<RuntimeConfig>(&raw) {
            Ok(mut cfg) => {
                //  明文 key 兼容但告警——C-04 要求凭证不落盘可被读取的
                // 位置；config.toml 用户自持可接受，但提示改用 `env:VAR` 引用
                // （与 `cli/cred.rs` keyring 优先级一致）。不拒绝以保持兼容。
                if !cfg.provider.api_key.is_empty()
                    && !cfg.provider.api_key.starts_with("env:")
                    && !cfg.provider.api_key.starts_with("${")
                {
                    tracing::warn!(
                        "config.toml 中 api_key 为明文，建议改用 env:VAR 引用（凭证更安全，C-04）"
                    );
                }
                // 解析前快照写 LKG（保留 env: 引用、剥离明文 key、0600）
                let lkg_snapshot = scrubbed_for_lkg(&cfg);
                resolve_env_vars(&mut cfg);
                if let (Ok(lkg_path), Ok(serialized)) = (
                    paths::last_known_good_path(),
                    toml::to_string(&lkg_snapshot),
                ) {
                    let _ =
                        crate::util::write_private(lkg_path.as_std_path(), serialized.as_bytes());
                }
                return Ok(cfg);
            }
            Err(e) => {
                // 解析失败，尝试 last-known-good 回退（let chains 合并嵌套 if）
                if let Ok(lkg_path) = paths::last_known_good_path()
                    && lkg_path.exists()
                    && let Some(mut lkg_cfg) = std::fs::read_to_string(&lkg_path)
                        .ok()
                        .and_then(|raw| toml::from_str::<RuntimeConfig>(&raw).ok())
                {
                    tracing::warn!("config.toml 解析失败 ({e})，回退到 last-known-good");
                    resolve_env_vars(&mut lkg_cfg);
                    return Ok(lkg_cfg);
                }
                return Err(RuntimeError::Config(format!(
                    "config.toml 解析失败且无 last-known-good: {e}"
                )));
            }
        }
    }

    // 无配置文件，用默认值
    let mut cfg = RuntimeConfig::default();
    resolve_env_vars(&mut cfg);
    Ok(cfg)
}

/// LKG 落盘前剥离敏感字段（C-04）：`api_key` **字面明文**不落第二处磁盘文件；
/// `env:` / `${}` 引用原文保留（回退时 `resolve_env_vars` 重新解析，凭证不断供）。
fn scrubbed_for_lkg(cfg: &RuntimeConfig) -> RuntimeConfig {
    fn is_env_reference(s: &str) -> bool {
        s.starts_with("env:") || s.starts_with("${")
    }
    let mut c = cfg.clone();
    if !is_env_reference(&c.provider.api_key) {
        c.provider.api_key = String::new();
    }
    if let Some(small) = &mut c.provider.small
        && !small.api_key.as_deref().is_some_and(is_env_reference)
    {
        small.api_key = None;
    }
    for fb in &mut c.provider.fallbacks {
        if !fb.api_key.as_deref().is_some_and(is_env_reference) {
            fb.api_key = None;
        }
    }
    for role_cfg in c.provider.roles.values_mut() {
        if !role_cfg.api_key.as_deref().is_some_and(is_env_reference) {
            role_cfg.api_key = None;
        }
    }
    c
}

/// 计算 config hash（用于 resume 时校验一致性）。
#[must_use]
pub fn config_hash(cfg: &RuntimeConfig) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    cfg.provider.model.hash(&mut h);
    cfg.provider.api_base.hash(&mut h);
    cfg.context.max_tool_iters.hash(&mut h);
    h.finish()
}

/// 从环境变量构建 provider 配置的快捷方法（用于 CLI `--provider` 覆盖）。
#[must_use]
pub fn provider_from_env() -> ProviderConfig {
    let mut p = ProviderConfig::default();
    if let Ok(base) = std::env::var("OPENAI_API_BASE") {
        p.api_base = base;
    }
    if let Ok(key) = std::env::var("OPENAI_API_KEY") {
        p.api_key = key;
    } else {
        p.api_key = "env:OPENAI_API_KEY".into();
    }
    if let Ok(model) = std::env::var("OPENAI_MODEL") {
        p.model = model;
    }
    p
}

/// 导出 `config.toml` 的 JSON Schema（Draft 2020-12，供编辑器补全与 `minicoding doctor --schema` 使用）。
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn config_json_schema() -> serde_json::Value {
    serde_json::json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$id": "urn:minicoding-rs:config-schema:v2",
        "title": "minicoding-rs RuntimeConfig",
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "revision": { "type": "integer", "minimum": 0, "default": 0 },
            "provider": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "default": { "type": "string", "enum": ["openai", "openai-responses", "anthropic", "ollama"], "default": "openai" },
                    "name": { "type": ["string", "null"] },
                    "api_base": { "type": "string", "default": "https://api.openai.com/v1" },
                    "api_key": { "type": "string" },
                    "model": { "type": "string", "default": "gpt-4o-mini" },
                    "timeout_sec": { "type": "integer", "minimum": 1, "default": 120 },
                    "max_retries": { "type": "integer", "minimum": 0, "default": 3 },
                    "small": {
                        "type": ["object", "null"],
                        "additionalProperties": false,
                        "required": ["model"],
                        "properties": {
                            "model": { "type": "string" },
                            "api_base": { "type": ["string", "null"] },
                            "api_key": { "type": ["string", "null"] }
                        }
                    },
                    "fallbacks": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["model"],
                            "properties": {
                                "kind": { "type": ["string", "null"], "enum": ["openai", "openai-responses", "anthropic", "ollama", null] },
                                "name": { "type": ["string", "null"] },
                                "api_base": { "type": ["string", "null"] },
                                "api_key": { "type": ["string", "null"] },
                                "model": { "type": "string" }
                            }
                        },
                        "default": []
                    },
                    "roles": {
                        "type": "object",
                        "additionalProperties": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["model"],
                            "properties": {
                                "kind": { "type": ["string", "null"], "enum": ["openai", "openai-responses", "anthropic", "ollama", null] },
                                "name": { "type": ["string", "null"] },
                                "api_base": { "type": ["string", "null"] },
                                "api_key": { "type": ["string", "null"] },
                                "model": { "type": "string" }
                            }
                        },
                        "default": {}
                    },
                    "supports_vision": {
                        "type": ["boolean", "null"],
                        "default": null,
                        "description": "Explicitly override multimodal vision capability for custom OpenAI-compatible gateways."
                    }
                }
            },
            "context": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "budget_ratio": { "type": "number", "minimum": 0.1, "maximum": 1.0, "default": 0.85 },
                    "max_tool_iters": { "type": "integer", "minimum": 1, "default": 50 },
                    "turn_timeout_sec": { "type": "integer", "minimum": 1, "default": 600 },
                    "compress": { "type": "boolean", "default": true },
                    "predictive_compact_enabled": { "type": "boolean", "default": false },
                    "predictive_baseline_growth_tokens": { "type": "integer", "minimum": 0, "default": 15000 },
                    "post_compact_max_files": { "type": "integer", "minimum": 0, "default": 5 },
                    "post_compact_token_budget": { "type": "integer", "minimum": 0, "default": 50000 },
                    "post_compact_max_tokens_per_file": { "type": "integer", "minimum": 0, "default": 5000 },
                    "compress_breaker_fail_threshold": { "type": "integer", "minimum": 1, "default": 3 },
                    "compress_breaker_force_end_threshold": { "type": "integer", "minimum": 1, "default": 5 },
                    "compress_breaker_thrash_threshold": { "type": "integer", "minimum": 1, "default": 2 },
                    "compress_breaker_cooldown_sec": { "type": "integer", "minimum": 0, "default": 60 },
                    "summarize_ratio": { "type": "number", "minimum": 0.0, "maximum": 1.0, "default": 0.5 },
                    "summarize_max_tokens": { "type": "integer", "minimum": 1, "default": 1024 },
                    "summarize_timeout_secs": { "type": "integer", "minimum": 1, "default": 30 },
                    "max_budget_usd": { "type": ["number", "null"], "minimum": 0.0, "default": null },
                    "soft_compact_messages": { "type": "integer", "minimum": 0, "default": 80 }
                }
            },
            "tools": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "enabled_groups": { "type": "array", "items": { "type": "string" } },
                    "fs_max_read_bytes": { "type": "integer", "minimum": 1024, "default": 1_048_576 },
                    "shell_timeout_sec": { "type": "integer", "minimum": 1, "default": 120 },
                    "shell_max_output_bytes": { "type": "integer", "minimum": 1024, "default": 1_048_576 },
                    "repeat_guard_thresholds": { "type": "array", "items": { "type": "integer", "minimum": 1 }, "default": [3, 5, 8] },
                    "parallel_reads": { "type": "integer", "minimum": 0, "default": 8 },
                    "allow_worktree_setup_hook": { "type": "boolean", "default": false },
                    "profile": { "type": "string", "enum": ["minimal", "standard", "full"], "default": "full" },
                    "deferred_tools": { "type": "boolean", "default": true }
                }
            },
            "storage": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "dir": { "type": "string", "default": "~/.minicoding/sessions" },
                    "backend": { "type": "string", "enum": ["jsonl", "sqlite"], "default": "sqlite" }
                }
            },
            "hooks": {
                "type": "object",
                "properties": {
                    "on_hook_error": { "type": "string", "enum": ["continue", "deny", "abort"], "default": "continue" },
                    "default_timeout_sec": { "type": "integer", "minimum": 1, "default": 30 }
                }
            },
            "verify": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "command": { "type": ["string", "null"], "default": null },
                    "max_retries": { "type": "integer", "minimum": 0, "default": 3 },
                    "timeout_sec": { "type": "integer", "minimum": 1, "default": 120 },
                    "review_diff": { "type": "boolean", "default": false }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    #![allow(unsafe_code)] // set_var/remove_var（Rust 2024 标记 unsafe）
    use super::*;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// LKG 保留 env: 引用原文、剥离字面明文 key、0600 权限。
    #[test]
    fn lkg_strips_plaintext_key_keeps_env_ref_and_0600() {
        let _guard = ENV_LOCK.lock().expect("env lock");
        let tmp = tempfile::tempdir().expect("tempdir");
        // SAFETY: 持有 ENV_LOCK 保证串行，无并发 set_var 风险。
        unsafe {
            std::env::set_var("MINICODING_HOME", tmp.path());
        }

        let config_path = paths::config_path().expect("config path");
        std::fs::write(
            &config_path,
            "[provider]\ndefault = \"openai\"\napi_key = \"sk-literal-secret-123\"\nmodel = \"gpt-4\"\n",
        )
        .expect("write config");

        let cfg = load_config().expect("load");
        assert_eq!(
            cfg.provider.api_key, "sk-literal-secret-123",
            "运行时配置保留明文 key"
        );

        let lkg_path = paths::last_known_good_path().expect("lkg path");
        let lkg_raw = std::fs::read_to_string(&lkg_path).expect("lkg written");
        assert!(
            !lkg_raw.contains("sk-literal-secret-123"),
            "LKG 不应包含字面明文 key: {lkg_raw}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&lkg_path)
                .expect("meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "LKG 应为 0600");
        }

        // env: 引用场景：引用原文保留，回退时可重新解析
        std::fs::write(
            &config_path,
            "[provider]\ndefault = \"openai\"\napi_key = \"env:S7_TEST_KEY\"\nmodel = \"gpt-4\"\n",
        )
        .expect("write config");
        // SAFETY: 同上。
        unsafe {
            std::env::set_var("S7_TEST_KEY", "sk-from-env");
        }
        let _ = load_config().expect("load 2");
        let lkg_raw2 = std::fs::read_to_string(&lkg_path).expect("lkg 2");
        assert!(
            lkg_raw2.contains("env:S7_TEST_KEY"),
            "env 引用应原样保留: {lkg_raw2}"
        );
        assert!(!lkg_raw2.contains("sk-from-env"), "解析后的值不应落 LKG");

        // SAFETY: 同上。
        unsafe {
            std::env::remove_var("S7_TEST_KEY");
            std::env::remove_var("MINICODING_HOME");
        }
    }

    #[test]
    fn hooks_config_default_is_empty() {
        let cfg = HooksConfig::default();
        assert_eq!(cfg.total_count(), 0);
        assert_eq!(cfg.on_hook_error, OnHookError::Continue);
        assert_eq!(cfg.default_timeout_sec, 30);
    }

    #[test]
    fn hooks_config_parses_from_toml() {
        let toml = r#"
[hooks]
on_hook_error = "deny"
default_timeout_sec = 15

[[hooks.PreToolUse]]
matcher = "fs.write"
command = "prettier --write ${TOOL_INPUT_path}"
timeout_sec = 10

[[hooks.PreToolUse]]
matcher = "shell.run"
command = "~/.minicoding/hooks/block-danger.sh"

[[hooks.PostToolUse]]
matcher = "fs.write|fs.edit"
command = "cargo fmt"

[[hooks.SessionStart]]
command = "git status --short"
"#;
        let cfg: RuntimeConfig = toml::from_str(toml).expect("parse");
        assert_eq!(cfg.hooks.on_hook_error, OnHookError::Deny);
        assert_eq!(cfg.hooks.default_timeout_sec, 15);
        assert_eq!(cfg.hooks.total_count(), 4);
        assert_eq!(cfg.hooks.pre_tool_use.len(), 2);
        assert_eq!(
            cfg.hooks.pre_tool_use[0].matcher.as_deref(),
            Some("fs.write")
        );
        assert_eq!(
            cfg.hooks.pre_tool_use[0].command,
            "prettier --write ${TOOL_INPUT_path}"
        );
        assert_eq!(cfg.hooks.pre_tool_use[0].timeout_sec, Some(10));
        assert_eq!(cfg.hooks.post_tool_use.len(), 1);
        assert_eq!(cfg.hooks.session_start.len(), 1);
        assert!(cfg.hooks.session_start[0].matcher.is_none());
    }

    #[test]
    fn hooks_config_empty_toml_uses_defaults() {
        let toml = "";
        let cfg: RuntimeConfig = toml::from_str(toml).expect("parse");
        assert_eq!(cfg.hooks.on_hook_error, OnHookError::Continue);
        assert_eq!(cfg.hooks.default_timeout_sec, 30);
        assert_eq!(cfg.hooks.total_count(), 0);
    }

    #[test]
    fn tools_config_parallel_reads_defaults_to_8() {
        let cfg = RuntimeConfig::default();
        assert_eq!(cfg.tools.parallel_reads, 8);
        // 旧配置文件无 `parallel_reads` 字段时回退默认 8（serde default）
        let parsed: RuntimeConfig =
            toml::from_str("[tools]\nfs_max_read_bytes = 42").expect("parse");
        assert_eq!(parsed.tools.parallel_reads, 8);
        // 显式声明 0 保持 0（关闭并行）
        let zero: RuntimeConfig = toml::from_str("[tools]\nparallel_reads = 0").expect("parse");
        assert_eq!(zero.tools.parallel_reads, 0);
    }

    #[test]
    fn config_json_schema_covers_all_runtime_config_sections() {
        let schema = config_json_schema();
        let props = schema["properties"]
            .as_object()
            .expect("schema top-level properties");
        let default_json = serde_json::to_value(RuntimeConfig::default()).expect("serialize");
        for (section, val) in default_json.as_object().expect("default object") {
            assert!(
                props.contains_key(section),
                "config_json_schema missing top-level RuntimeConfig section `{section}`"
            );
            if let Some(sub_obj) = val.as_object()
                && let Some(sub_props) =
                    props[section].get("properties").and_then(|p| p.as_object())
            {
                for sub_key in sub_obj.keys() {
                    if section == "hooks" && !sub_props.contains_key(sub_key) {
                        // hooks allows dynamic event arrays via additionalProperties
                        continue;
                    }
                    assert!(
                        sub_props.contains_key(sub_key),
                        "config_json_schema missing nested field `{section}.{sub_key}`"
                    );
                }
            }
        }
    }
}
