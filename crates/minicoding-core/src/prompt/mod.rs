//! Prompt 管道（9 个内置 `PromptContributor` 按固定顺序拼接，见 `docs/architecture.md`）。
//!
//! 设计目标：
//! - **可组合**：每个来源是一个 `PromptContributor`，独立实现；
//! - **可扩展**：附加 contributor（路径规则、实时记忆、会话进度）通过 `Extension` 段注入；
//! - **prompt cache 友好**：稳定段（1–6）排前，易变段（7–9）排后，以 `EPHEMERAL_SYSTEM_DELIMITER` 分隔。
//!
//! 9 段顺序（`PromptSectionOrder` 枚举）：`Identity` / `System` / `ProjectRules` /
//! `TaskGuidelines` / `Communication` / `Environment` / `ToolSummary` / `Extension` / `Skills`。
//! 同 order 内多个 contributor 按 `contributor_name` 稳定排序（避免非确定性）。
//!
//! `PromptPipeline::build` 把所有 contributor 的输出聚合为单个 system prompt 字符串，
//! 同时保留分段信息供 `OTel` span 记录每段 token 数。

pub mod context;
pub mod contributors;
pub mod pipeline;
pub mod trait_def;

pub use context::{GitInfo, Platform, ProjectDoc, PromptContext};
pub use contributors::builtin_contributors;
pub use pipeline::{EPHEMERAL_SYSTEM_DELIMITER, PromptPipeline, SystemPrompt};
pub use trait_def::{PromptContributor, PromptSection, PromptSectionOrder};
