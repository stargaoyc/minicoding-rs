//! Server 端 Runtime 构造（复用 `minicoding-sdk` 单一装配根）。
//!
//! 与 CLI/TUI 共享工具注册、Hooks/asyncRewake、AutoMemory、PromptPipeline、
//! 进程内 Subagent（含 Worktree 隔离）与凭证加载；唯一差异是交互层固定注入
//! `ServerPrompter`（或 `LspPrompter`）。

use anyhow::{Context, Result};
use camino::Utf8PathBuf;
use minicoding_core::config::{ProviderConfig, SmallProviderConfig};
use minicoding_core::context::ContextManagerImpl;
use minicoding_core::memory::{MemoryStore, SessionSummarizer};
use minicoding_core::model::Session;
use minicoding_core::policy::{
    BuiltinPolicy, PermissionMode, PermissionPolicy, PermissionPrompter,
};
use minicoding_core::provider::{LlmProvider, Tokenizer};
use minicoding_core::runtime::{Runtime, RuntimeBuilder};
use minicoding_core::sandbox::{SandboxDriver, SandboxPolicy};
use minicoding_core::skill::SkillStore;
use minicoding_core::storage::AuditSink;
use minicoding_core::tool::ToolRegistry;
use minicoding_providers::{
    ANTHROPIC_PROVIDER_ID, AnthropicProvider, OLLAMA_DEFAULT_API_BASE, OLLAMA_PROVIDER_ID,
    OllamaProvider, OpenAiProvider, PROVIDER_ID as OPENAI_PROVIDER_ID, RetryConfig, RetryProvider,
    TiktokenTokenizer,
};
use minicoding_store::{
    AutoMemory, DiskSkillStore, LongTermMemory, ProjectDocLoaderImpl, SessionSummarizerImpl,
    StorageBundle, find_repo_root, inject_project_doc_sync,
};
use std::sync::Arc;

/// Server 端 Runtime 构造参数。
#[derive(Debug, Clone)]
pub struct ServerRuntimeParams {
    /// LLM provider 类型（`openai`/`anthropic`/`ollama`）。
    pub provider_kind: String,
    /// 自定义 provider 显示名（用于日志/metrics/UI，不影响协议分派）。
    ///
    /// `None` 时回退到 `provider_kind`；设置后允许为 `OpenAI` 兼容 API
    /// （`DeepSeek`/`Moonshot`/`vLLM` 等）指定可读名称。与 CLI `--provider-name` 对齐。
    pub provider_name: Option<String>,
    /// API base URL。
    pub api_base: String,
    /// API key（Ollama 可为空）。
    pub api_key: String,
    /// 模型名称。
    pub model: String,
    /// 工作目录。
    pub workdir: Utf8PathBuf,
    /// 系统 prompt 覆盖（`None` 用默认）。
    pub system: Option<String>,
    /// 初始权限模式。
    pub permission_mode: PermissionMode,
    /// 沙箱策略（`--preset` 解析结果，见 `minicoding_policy::Preset`）。
    pub sandbox_policy: SandboxPolicy,
    /// LLM 请求超时（秒，默认 120）。
    pub timeout_sec: u64,
    /// LLM 请求最大重试（默认 3，C-13 bounded retries）。
    pub max_retries: u32,
    /// 小 LLM 模型名（`None` 不启用：摘要/压缩用主 provider，见 `design.md` §3.8）。
    pub small_model: Option<String>,
    /// 单 turn 超时（秒，默认 600）。
    pub turn_timeout_sec: u64,
    /// 上下文压缩开关（默认开启）。
    pub compress: bool,
}

/// Server 侧工具装配：直接委托 `crate::sdk::builder::assemble_sdk_tool_registry` 保证与 CLI/TUI 零漂移。
#[must_use]
pub fn assemble_server_tool_registry(
    event_bus: &minicoding_core::runtime::EventBus,
    skill_store: Arc<dyn SkillStore>,
) -> ToolRegistry {
    let long_term_store: Arc<dyn MemoryStore> = Arc::new(LongTermMemory::default());
    let auto_memory: Arc<AutoMemory> = Arc::new(AutoMemory::default());
    crate::sdk::builder::assemble_sdk_tool_registry(
        event_bus,
        long_term_store,
        auto_memory,
        skill_store,
    )
}

/// 构造 server 端 `Runtime`。
///
/// `prompter` 由 `SessionManager` 提供（`ServerPrompter`，共享 pending map）。
/// `preloaded` 为 `Some` 时构造的 Runtime 使用该会话（恢复历史会话用，
/// `SessionManager::restore_session`），其消息已落盘，后续 `storage.append`
/// 写入同一会话文件；调用方需另行调用 `Runtime::restore_history` 回填上下文。
/// 沙箱策略默认 `WorkspaceWrite { workdir, [] }`。
///
/// # Errors
/// API key 缺失、provider 构造失败、存储目录不可用时返回错误。
#[allow(clippy::too_many_lines)] // 组装流程线性展开
pub fn build_runtime(
    params: &ServerRuntimeParams,
    prompter: Arc<dyn PermissionPrompter>,
    preloaded: Option<Session>,
) -> Result<Runtime> {
    build_runtime_with_storage(params, prompter, preloaded, None)
}

/// 构造 server 端 `Runtime`，允许 `SessionManager` 注入共享的 [`StorageBundle`]（避免每会话重复打开 SQLite 连接）。
///
/// # Errors
/// API key 缺失、provider 构造失败、存储目录不可用时返回错误。
#[allow(clippy::too_many_lines)]
pub fn build_runtime_with_storage(
    params: &ServerRuntimeParams,
    prompter: Arc<dyn PermissionPrompter>,
    preloaded: Option<Session>,
    shared_storage: Option<StorageBundle>,
) -> Result<Runtime> {
    let ServerRuntimeParams {
        provider_kind,
        provider_name,
        api_base,
        api_key,
        model,
        workdir,
        system,
        permission_mode,
        sandbox_policy,
        timeout_sec,
        max_retries,
        small_model,
        turn_timeout_sec,
        compress,
    } = params.clone();

    // 1. 构造 config（从用户 config.toml 继承 hooks/tools/context 细节，并应用会话覆盖参数）
    let mut config = minicoding_core::config::load_config().unwrap_or_default();
    config.provider.default.clone_from(&provider_kind);
    config.provider.name = provider_name;
    config.provider.api_base = api_base;
    config.provider.api_key = api_key;
    config.provider.model = model;
    config.provider.timeout_sec = timeout_sec;
    config.provider.max_retries = max_retries;
    config.provider.small = small_model.map(|m| SmallProviderConfig {
        model: m,
        api_base: None,
        api_key: None,
    });
    config.context.turn_timeout_sec = turn_timeout_sec;
    config.context.compress = compress;

    // 2. 校验 API key（Ollama 免鉴权）；缺失时走 SDK 统一凭证加载（OS keyring -> 0600 credentials fallback）
    let is_ollama = provider_kind == OLLAMA_PROVIDER_ID;
    if !is_ollama && config.provider.api_key.is_empty() {
        match crate::sdk::cred::load_api_key() {
            Ok(Some(key)) => {
                tracing::info!("API key loaded via credential store fallback");
                config.provider.api_key = key;
            }
            Ok(None) => {
                anyhow::bail!(
                    "API key 未配置：CLI `--api-key` / 环境变量 `OPENAI_API_KEY` / OS keyring / `minicoding cred store` 均未提供"
                );
            }
            Err(e) => {
                tracing::warn!(error = %e, "credential store unavailable");
                anyhow::bail!(
                    "API key 未配置且凭证存储不可用：{e}。请用 `minicoding cred store` 或 `--api-key` 提供"
                );
            }
        }
    }

    // 3. 构造 provider（含 RetryProvider 装饰器，C-13 bounded retries）
    let main_provider: Arc<dyn LlmProvider> =
        build_provider(&provider_kind, &config.provider).context("provider 构造失败")?;
    let retry_config = RetryConfig {
        max_retries: config.provider.max_retries,
        initial_backoff_ms: 500,
        max_backoff_ms: 30_000,
        request_timeout: std::time::Duration::from_secs(config.provider.timeout_sec),
    };
    let main_provider: Arc<dyn LlmProvider> =
        Arc::new(RetryProvider::new(main_provider, retry_config.clone()));

    // 3b. 构造 small provider（[provider.small] 独立小 LLM 配置，与 CLI 一致）
    //     未配置时退化为 `None`，由后续逻辑回退到主 provider。
    //     配置 `api_base`/`api_key` 为 `None` 时继承主 provider（典型：同一 OpenAI
    //     账号但换便宜模型做摘要/压缩，降本见 `design.md` §3.8）。
    //     small provider 始终用 OpenAI 兼容协议（与 CLI builder 对齐）。
    let small_provider: Option<Arc<dyn LlmProvider>> = match &config.provider.small {
        Some(small_cfg) => match build_small_provider(small_cfg, &config.provider) {
            Ok(p) => {
                let p: Arc<dyn LlmProvider> = Arc::new(p);
                Some(Arc::new(RetryProvider::new(p, retry_config)))
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "small provider 构造失败，摘要/压缩回退到主 provider"
                );
                None
            }
        },
        None => None,
    };
    // 摘要用 provider：small 优先，回退主 provider（保证 L2 摘要始终可用）。
    let summary_provider: Arc<dyn LlmProvider> = small_provider
        .clone()
        .map_or_else(|| main_provider.clone(), |p| p);

    // 4. 复用共享存储包或按 config.storage.backend 构造统一存储包（JSONL 或 SQLite WAL）
    let storage_bundle = match shared_storage {
        Some(bundle) => bundle,
        None => StorageBundle::open_default(config.storage.backend).context("初始化存储后端失败")?,
    };
    let audit: Arc<dyn AuditSink> = storage_bundle.audit_sink();

    let driver: Arc<dyn SandboxDriver> = Arc::from(minicoding_sandbox::detect_driver());
    let sandbox_pair = (driver.clone(), sandbox_policy.clone());
    let hook_registry = crate::sdk::builder::build_hook_registry_with_audit(
        &config.hooks,
        Some(&sandbox_pair),
        audit.clone(),
    );

    let event_bus = minicoding_core::runtime::EventBus::new();
    let long_term_store: Arc<dyn MemoryStore> = Arc::new(LongTermMemory::default());
    let auto_memory: Arc<AutoMemory> = Arc::new(AutoMemory::default());
    let memory_query_slot: crate::sdk::builder::MemoryQuerySlot =
        Arc::new(std::sync::Mutex::new(None));
    let skill_store: Arc<dyn SkillStore> = match DiskSkillStore::new(&workdir) {
        Ok(s) => Arc::new(s),
        Err(_) => Arc::new(minicoding_core::skill::NoopSkillStore),
    };

    // 4b. system prompt（显式 system 覆盖走静态注入；否则启用统一 PromptPipeline 含 AutoMemory/Skills）
    let has_custom_system = system.is_some();
    let system_prompt =
        system.unwrap_or_else(|| "You are minicoding, a terminal AI coding assistant.".to_string());
    let system_prompt = {
        let repo_root = find_repo_root(&workdir).unwrap_or_else(|| workdir.clone());
        let loader = ProjectDocLoaderImpl::new(repo_root, workdir.clone());
        match loader.load_sync() {
            Ok(doc) => match inject_project_doc_sync(&system_prompt, &doc) {
                Ok(injected) => injected,
                Err(e) => {
                    tracing::warn!("server 注入项目文档失败: {e}");
                    system_prompt
                }
            },
            Err(e) => {
                tracing::warn!("server 加载项目文档失败: {e}");
                system_prompt
            }
        }
    };
    let prompt_pipeline = if has_custom_system {
        None
    } else {
        crate::sdk::builder::build_prompt_pipeline(
            &workdir,
            auto_memory.clone(),
            long_term_store.clone(),
            memory_query_slot,
            &skill_store,
        )
    };

    // 5. 构造 context manager（ContextManagerImpl + TiktokenTokenizer + 4 级压缩 + 审计 + Hook + PromptPipeline）
    let tokenizer: Option<Arc<dyn Tokenizer>> =
        match TiktokenTokenizer::new_for_model(&config.provider.model) {
            Ok(t) => Some(Arc::new(t)),
            Err(e) => {
                tracing::warn!("Tiktoken 构造失败（{e}），降级为 SimpleContextManager（无压缩）");
                None
            }
        };
    let ctx: Arc<dyn minicoding_core::context::ContextManager> = match tokenizer.clone() {
        Some(tok) => {
            let context_window = main_provider.capabilities().context_window;
            let mut mgr = ContextManagerImpl::new(
                system_prompt.clone(),
                tok,
                context_window,
                Some(summary_provider.clone()),
            )
            .with_circuit_breaker_config(minicoding_core::context::CircuitBreakerConfig {
                fail_threshold: config.context.compress_breaker_fail_threshold,
                force_end_threshold: config.context.compress_breaker_force_end_threshold,
                thrash_threshold: config.context.compress_breaker_thrash_threshold,
                cooldown: std::time::Duration::from_secs(
                    config.context.compress_breaker_cooldown_sec,
                ),
            })
            .with_summarize_config(minicoding_core::context::SummarizeConfig {
                ratio: config.context.summarize_ratio,
                max_summary_tokens: config.context.summarize_max_tokens,
                llm_timeout_secs: config.context.summarize_timeout_secs,
            })
            .with_budget_ratio(f64::from(config.context.budget_ratio))
            .with_hook_registry(hook_registry.clone());
            mgr.set_audit(audit.clone());
            let mgr = if let Some((pipeline, ctx_template)) = prompt_pipeline {
                mgr.with_prompt_pipeline(pipeline, ctx_template)
            } else {
                mgr
            };
            Arc::new(mgr)
        }
        None => Arc::new(minicoding_core::context::SimpleContextManager::new(
            system_prompt.clone(),
        )),
    };

    // 6. 从统一存储包获取 Storage + EventStore + SnapshotStore
    let storage = storage_bundle.storage();
    let event_store = storage_bundle.event_store();
    let snapshot_store = storage_bundle.snapshot_store();

    // 7. 构造 tool registry（与 SDK 共用单一装配函数）
    let tools = crate::sdk::builder::assemble_sdk_tool_registry(
        &event_bus,
        long_term_store,
        auto_memory,
        skill_store.clone(),
    );

    // 8. 构造权限策略
    let policy: Arc<dyn PermissionPolicy> = Arc::new(BuiltinPolicy::new());

    // 9. 构造 SessionSummarizer 与 SubagentRunner（含 Worktree 隔离）
    let summarizer: Arc<dyn SessionSummarizer> = Arc::new(SessionSummarizerImpl::new(
        summary_provider,
        Some(main_provider.clone()),
    ));
    let child_tokenizer = tokenizer.unwrap_or_else(crate::sdk::subagent::fallback_tokenizer);
    let subagent_inner = crate::sdk::InProcessSubagentRunner::new(
        main_provider.clone(),
        child_tokenizer,
        system_prompt,
        storage.clone(),
        prompter.clone(),
        policy.clone(),
        audit.clone(),
        Some(sandbox_pair),
        config.clone(),
        workdir.clone(),
        permission_mode,
    );
    let subagent_runner: Arc<dyn minicoding_core::agent::SubagentRunner> =
        Arc::new(minicoding_tools::WorktreeSubagentRunner::new(
            Arc::new(subagent_inner),
            workdir.clone(),
        ));

    // 10. 组装 RuntimeBuilder
    let mut builder = RuntimeBuilder::new()
        .provider(main_provider)
        .context(ctx)
        .storage(storage)
        .tools(tools)
        .config(config)
        .workdir(workdir.clone())
        .policy(policy)
        .prompter(prompter)
        .audit(audit)
        .session_summarizer(summarizer)
        .permission_mode(permission_mode)
        .events(event_bus)
        .subagent_runner(subagent_runner)
        .event_store(event_store)
        .snapshot_store(snapshot_store)
        .skill_store(skill_store)
        .with_async_rewake_scheduler(crate::sdk::builder::build_rewake_scheduler())
        .with_policy_persist(minicoding_core::paths::policy_path().ok().map(|p| {
            std::sync::Arc::new(minicoding_core::policy::PolicyPersist::with_workdir(
                p,
                workdir.clone(),
            ))
        }))
        .with_tool_middleware(Arc::new(
            minicoding_core::tool::ToolOutputSpillMiddleware::default(),
        ));

    #[cfg(feature = "lsp-client")]
    {
        builder = builder.with_tool_middleware(Arc::new(
            minicoding_tools::LspDiagnosticsMiddleware::new(
                minicoding_tools::LspClientManager::shared(),
            ),
        ));
    }

    if let Some(registry) = hook_registry {
        builder = builder.hook_registry(registry);
    }

    let journal: Arc<dyn minicoding_core::journal::Journal> = Arc::new(
        minicoding_core::journal::FileChangeJournal::new(Some(workdir.clone())),
    );
    builder = builder.journal(journal);

    if let Ok(cp_store) = minicoding_store::ShadowGitCheckpointStore::open_default() {
        builder = builder.checkpoint_store(Arc::new(cp_store));
    }

    if let Some(s) = preloaded {
        builder = builder.session(s);
    }

    builder = builder
        .sandbox_driver(driver)
        .sandbox_policy(sandbox_policy)
        .sandbox_denial_detector(Arc::new(minicoding_sandbox::DenialDetector::new()))
        .sandbox_denial_breaker(Arc::new(
            minicoding_sandbox::SandboxCircuitBreaker::default_thresholds(),
        ));

    let mut rt = builder.build().map_err(anyhow::Error::msg)?;

    // 11. 注册依赖 Runtime 自身引用的动态工具（plan.exit / task.spawn）
    let plan_controller = rt.plan_controller();
    let subagent_runner = rt.subagent_runner();
    rt.register_dynamic_tool(Arc::new(minicoding_tools::PlanExit::new(
        plan_controller.clone(),
    )));
    rt.register_dynamic_tool(Arc::new(minicoding_tools::TaskSpawn::new(
        subagent_runner,
        plan_controller,
    )));

    Ok(rt)
}

/// 按 `provider_kind` 分派构造主 provider（与 CLI builder 一致）。
fn build_provider(
    kind: &str,
    cfg: &minicoding_core::config::ProviderConfig,
) -> Result<Arc<dyn LlmProvider>, minicoding_core::model::LlmError> {
    match kind {
        OPENAI_PROVIDER_ID => Ok(Arc::new(OpenAiProvider::with_name(
            cfg.name.clone(),
            &cfg.api_base,
            &cfg.api_key,
            &cfg.model,
        )?)),
        ANTHROPIC_PROVIDER_ID => Ok(Arc::new(AnthropicProvider::with_name(
            cfg.name.clone(),
            &cfg.api_base,
            &cfg.api_key,
            &cfg.model,
        )?)),
        OLLAMA_PROVIDER_ID => {
            let api_base = if cfg.api_base.is_empty() {
                OLLAMA_DEFAULT_API_BASE.to_string()
            } else {
                cfg.api_base.clone()
            };
            Ok(Arc::new(OllamaProvider::with_name(
                cfg.name.clone(),
                api_base,
                &cfg.model,
            )?))
        }
        other => Err(minicoding_core::model::LlmError::Client {
            status: 400,
            body: format!("未知 provider `{other}`：支持 `openai`/`anthropic`/`ollama`"),
        }),
    }
}

/// 根据 `[provider.small]` 配置构造 small provider（与 CLI builder 一致）。
///
/// `small_cfg.api_base`/`api_key` 为 `None` 时继承主 `[provider]` 配置：
/// 让用户用便宜模型（如 `gpt-4o-mini`）做摘要/压缩/记忆提取，降本见
/// `design.md` §3.8。small provider 始终用 `OpenAI` 兼容协议。
///
/// # Errors
/// `OpenAiProvider::new` 失败时返回 `LlmError` 描述（reqwest 初始化失败、
/// tiktoken 词表加载失败等）。
fn build_small_provider(
    small_cfg: &SmallProviderConfig,
    main_cfg: &ProviderConfig,
) -> Result<OpenAiProvider, minicoding_core::model::LlmError> {
    let api_base = small_cfg
        .api_base
        .clone()
        .unwrap_or_else(|| main_cfg.api_base.clone());
    let api_key = small_cfg
        .api_key
        .clone()
        .unwrap_or_else(|| main_cfg.api_key.clone());
    OpenAiProvider::new(&api_base, &api_key, &small_cfg.model)
}
