//! # minicoding-core
//!
//! 抽象层 + `Runtime` 编排（零实现）。
//!
//! 仅含：数据模型、核心 trait 定义、`Runtime` 聚合根与 `Agent` 循环、事件总线、配置、
//! `OTel` 初始化与 span 辅助、路径约定。不含任何领域实现逻辑（压缩算法、黑名单正则、
//! landlock ruleset、rmcp 调用、`JSONL` 写入等）。
//!
//! 依赖方向：core 不依赖任何领域 crate；领域 crate 依赖 core。
//! 依赖约束：仅"轻量 + 无平台/网络"的依赖（见 `modules.md` §1.4、§15.6）。
//!
//! 详见 `docs/modules.md` §1、`docs/design.md` §1。

extern crate self as minicoding_core;

pub mod agent;
pub mod config;
pub mod context;
pub mod hooks;
pub mod journal;
pub mod mcp;
pub mod memory;
pub mod metrics;
pub mod model;
pub mod otel;
pub mod paths;
pub mod policy;
pub mod prompt;
pub mod provider;
pub mod runtime;
pub mod sandbox;
pub mod skill;
pub mod storage;
#[cfg(feature = "test-util")]
pub mod testing;
pub mod tool;
pub mod util;

/// 常用类型 re-export。
pub mod prelude {
    pub use crate::agent::{NoopSubagentRunner, SubagentRunner};
    pub use crate::config::{HookEntry, HooksConfig, RuntimeConfig};
    pub use crate::context::{
        CompactionSummary, ContextBreakdown, ContextManager, ContextSnapshot,
    };
    pub use crate::hooks::{
        DispatchConfig, DispatchResult, Hook, HookDecision, HookError, HookEvent, HookInput,
        HookMatcher, HookOutput, HookRegistry, NoopHookRegistry, OnHookError, VerdictSerde,
    };
    pub use crate::journal::{
        CheckpointId, CheckpointRecord, CheckpointStore, DiffEntry, FileChange,
        NoopCheckpointStore, OpId, RewindMode, RewindReport, UndoReport,
    };
    pub use crate::mcp::{McpClient, McpScope, McpServerConfig, McpTransport, ToolHint};
    pub use crate::memory::ProjectDocLoader;
    pub use crate::metrics;
    pub use crate::model::{
        Attachment, ContentBlock, ContextHint, Isolation, JournalError, LlmError, McpError,
        MemoryError, MergeStrategy, Message, MessageMeta, MessageSource, PolicyError, PromptError,
        Role, RuntimeError, Session, SessionId, SessionMeta, SideEffect, StopReason, StorageError,
        SubagentResult, SubagentSpec, SubagentType, Task, TaskStatus, Thoroughness, ToolCall,
        ToolCallId, ToolContent, ToolError, ToolResult, ToolResultMeta, ToolSchema, TurnOutcome,
        UserInput, WorktreeSpec,
    };
    pub use crate::policy::{
        Decision, NoopPolicy, NoopPrompter, PermissionContext, PermissionMode, PermissionPolicy,
        PermissionPrompt, PermissionPrompter, PlanModeController, PlanModeSnapshot,
        PreApprovedPrompt, PromptOption, Risk, Verdict,
    };
    pub use crate::prompt::{
        GitInfo, Platform, ProjectDoc, PromptContext, PromptContributor, PromptPipeline,
        PromptSection, PromptSectionOrder, SystemPrompt, builtin_contributors,
    };
    pub use crate::provider::{
        BoxFuture, Capabilities, ChatRequest, Delta, GenerationParams, LlmProvider, Tokenizer,
        ToolCallDelta, Usage,
    };
    pub use crate::runtime::{
        Runtime, RuntimeBuilder, SessionActor, SessionCommand, SessionHandle, SessionStatus,
        TurnPhase, WorkspaceSnapshot,
    };
    pub use crate::sandbox::{
        BreakerState, DenialMatch, DenialSignature, NoopDenialDetector, NoopDenialTracker,
        NoopDriver, SandboxDenialDetector, SandboxDenialTracker, SandboxDenyKind, SandboxDriver,
        SandboxError, SandboxPolicy, hard_trip_summary, soft_trip_reminder,
    };
    pub use crate::skill::{NoopSkillStore, Skill, SkillError, SkillInfo, SkillStore};
    pub use crate::storage::{
        AtomicSessionOutbox, AuditKind, AuditRecord, AuditSink, EventRecord, EventStore, NoopAudit,
        NoopEventStore, NoopSnapshotStore, PersistedEvent, SCHEMA_VERSION, SNAPSHOT_INTERVAL,
        SessionSnapshot, SessionState, SnapshotStore, Storage, try_persist,
    };
    pub use crate::tool::{
        SpillRead, Tool, ToolCallRequest, ToolContext, ToolMiddleware, ToolNext,
        ToolOutputSpillMiddleware, ToolPipeline, ToolRegistry,
    };
    pub use crate::util::circuit_breaker::{CircuitBreaker, CircuitBreakerConfig};
}

#[cfg(all(test, feature = "ts"))]
mod ts_export {
    use std::path::Path;
    use ts_rs::TS;

    /// 显式按需导出 `minicoding-core` 的 TypeScript 契约到 `crates/minicoding-web/src/api/generated/`。
    ///
    /// 默认 `#[ignore]`，避免常规 `cargo test --all-features` 写盘污染前端生成目录或产生重复 `bindings/` 目录；
    /// 由 `pnpm --dir crates/minicoding-web run gen-types` 显式调用。
    #[test]
    #[ignore = "run via `pnpm --dir crates/minicoding-web run gen-types`"]
    fn export_ts_bindings() -> Result<(), ts_rs::ExportError> {
        let out_dir =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../minicoding-web/src/api/generated");
        crate::model::Role::export_all_to(&out_dir)?;
        crate::model::ContentBlock::export_all_to(&out_dir)?;
        crate::model::MessageSource::export_all_to(&out_dir)?;
        crate::model::MessageMeta::export_all_to(&out_dir)?;
        crate::model::CompressedRange::export_all_to(&out_dir)?;
        crate::model::Message::export_all_to(&out_dir)?;
        crate::model::SessionMeta::export_all_to(&out_dir)?;
        crate::model::Session::export_all_to(&out_dir)?;
        crate::model::StopReason::export_all_to(&out_dir)?;
        crate::model::ContextHint::export_all_to(&out_dir)?;
        crate::model::Attachment::export_all_to(&out_dir)?;
        crate::model::TaskStatus::export_all_to(&out_dir)?;
        crate::model::Task::export_all_to(&out_dir)?;
        crate::model::SideEffect::export_all_to(&out_dir)?;
        crate::model::ToolCall::export_all_to(&out_dir)?;
        crate::model::ToolSchema::export_all_to(&out_dir)?;
        crate::model::ToolContent::export_all_to(&out_dir)?;
        crate::model::SandboxDenyInfo::export_all_to(&out_dir)?;
        crate::model::ToolResultMeta::export_all_to(&out_dir)?;
        crate::model::ToolResult::export_all_to(&out_dir)?;
        crate::policy::Decision::export_all_to(&out_dir)?;
        crate::policy::PermissionMode::export_all_to(&out_dir)?;
        crate::policy::PreApprovedPrompt::export_all_to(&out_dir)?;
        crate::policy::PermissionPrompt::export_all_to(&out_dir)?;
        crate::policy::Risk::export_all_to(&out_dir)?;
        crate::policy::PromptOption::export_all_to(&out_dir)?;
        crate::sandbox::SandboxDenyKind::export_all_to(&out_dir)?;
        Ok(())
    }

    /// `ts-rs` 零漂移守卫：确保仓库内 `SessionMeta.ts` 与 Rust 结构体导出声明精确一致。
    #[test]
    fn ts_bindings_match_checked_in_session_meta_dts() {
        let decl = crate::model::SessionMeta::decl();
        let gen_path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../minicoding-web/src/api/generated/SessionMeta.ts");
        let checked_in = std::fs::read_to_string(&gen_path).expect("read SessionMeta.ts");
        assert!(
            checked_in.contains(&decl),
            "SessionMeta.ts drifted from ts-rs decl:\nexpected:\n{decl}\nactual:\n{checked_in}"
        );
    }
}
