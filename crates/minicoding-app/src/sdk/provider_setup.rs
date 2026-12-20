//! Provider、PromptPipeline、Hook 与 Rewake 装配原语（自 `builder.rs` 拆分，供 CLI/SDK/Server 复用）。

use camino::Utf8PathBuf;
use minicoding_core::config::{ProviderConfig, SmallProviderConfig};
use minicoding_core::hooks::HookRegistry;
use minicoding_core::memory::MemoryStore;
#[cfg(feature = "extensions")]
use minicoding_core::model::SessionId;
use minicoding_core::provider::LlmProvider;
use minicoding_core::sandbox::{SandboxDriver, SandboxPolicy};
use minicoding_core::storage::AuditSink;
use minicoding_providers::{
    ANTHROPIC_PROVIDER_ID, AnthropicProvider, FallbackConfig, FallbackProvider,
    OLLAMA_DEFAULT_API_BASE, OLLAMA_PROVIDER_ID, OPENAI_RESPONSES_PROVIDER_ID, OllamaProvider,
    OpenAiProvider, OpenAiResponsesProvider, PROVIDER_ID as OPENAI_PROVIDER_ID, RetryConfig,
    RetryProvider, RoleRouter,
};
use minicoding_store::{AutoMemory, ProjectDocLoaderImpl, inject_project_doc_sync};
use std::sync::Arc;

/// 构造带审计与 OS 沙箱的 `HookRegistry`（供 CLI/SDK/Server 单一装配根复用）。
#[must_use]
pub fn build_hook_registry_with_audit(
    cfg: &minicoding_core::config::HooksConfig,
    sandbox_pair: Option<&(Arc<dyn SandboxDriver>, SandboxPolicy)>,
    audit: Arc<dyn AuditSink>,
) -> Option<Arc<dyn HookRegistry>> {
    #[cfg(feature = "hooks")]
    {
        Some(Arc::new(
            minicoding_core::hooks::build_registry_from_config(
                cfg,
                sandbox_pair.map(|(d, p)| (d, p)),
            )
            .with_audit(audit),
        ) as Arc<dyn HookRegistry>)
    }
    #[cfg(not(feature = "hooks"))]
    {
        let _ = (cfg, sandbox_pair, audit);
        None
    }
}

/// 构造 `AsyncRewakeScheduler`（`hooks` feature 开启时返回受控调度器，否则返回 Noop）。
#[must_use]
pub fn build_rewake_scheduler() -> Arc<dyn minicoding_core::hooks::AsyncRewakeScheduler> {
    #[cfg(feature = "hooks")]
    {
        Arc::new(minicoding_core::hooks::ManagedRewakeScheduler::new())
    }
    #[cfg(not(feature = "hooks"))]
    {
        Arc::new(minicoding_core::hooks::NoopAsyncRewakeScheduler)
    }
}

/// 构造标准 `PromptPipeline` 与 `PromptContext` 模板（供 CLI/SDK/Server 复用）。
#[must_use]
pub fn build_prompt_pipeline(
    workdir: &Utf8PathBuf,
    auto_memory: Arc<AutoMemory>,
    long_term_store: Arc<dyn MemoryStore>,
    skill_store: &Arc<dyn minicoding_core::skill::SkillStore>,
    storage_bundle: &minicoding_store::StorageBundle,
) -> Option<(
    Arc<minicoding_core::prompt::PromptPipeline>,
    minicoding_core::prompt::PromptContext,
)> {
    #[cfg(feature = "extensions")]
    {
        let user_rules = load_long_term_content_sync();
        let project_rules = load_project_doc_sync(workdir);
        let identity = load_identity_content_sync();
        let ctx_template =
            minicoding_core::prompt::PromptContext::new(SessionId::new(), workdir.clone())
                .with_user_rules(minicoding_core::prompt::MemoryBlock {
                    content: user_rules,
                    source_path: Some(
                        minicoding_core::paths::memory_dir()
                            .map_or_default(|d| d.join("long_term.md").to_string()),
                    ),
                })
                .with_project_rules(minicoding_core::prompt::ProjectDoc {
                    content: project_rules.content,
                    layers: project_rules.layers,
                })
                .with_skills(skill_store.list_skills());
        let mut contributors = minicoding_core::prompt::builtin_contributors(&identity);
        let mut auto_contrib = minicoding_store::auto_contributor::AutoMemoryContributor::new(
            auto_memory,
            minicoding_store::auto_contributor::DEFAULT_MAX_CHARS,
        )
        .with_long_term_store(long_term_store);
        #[cfg(feature = "sqlite")]
        if let Some(sqlite) = storage_bundle.sqlite_store() {
            auto_contrib = auto_contrib.with_sqlite_store(sqlite);
        }
        #[cfg(not(feature = "sqlite"))]
        let _ = storage_bundle;
        contributors.push(Arc::new(auto_contrib));
        let pipeline = Arc::new(minicoding_core::prompt::PromptPipeline::with_contributors(
            contributors,
        ));
        Some((pipeline, ctx_template))
    }
    #[cfg(not(feature = "extensions"))]
    {
        let _ = (
            workdir,
            auto_memory,
            long_term_store,
            skill_store,
            storage_bundle,
        );
        None
    }
}

/// 加载项目文档（AGENTS.md 分层）并包裹 `<project_doc>` 注入 system prompt（best effort）。
pub(crate) fn load_and_inject_project_doc(workdir: &Utf8PathBuf, base_system: &str) -> String {
    let repo_root = minicoding_store::find_repo_root(workdir).unwrap_or_else(|| workdir.clone());
    let loader = ProjectDocLoaderImpl::new(repo_root, workdir.clone());
    match loader.load_sync() {
        Ok(doc) => match inject_project_doc_sync(base_system, &doc) {
            Ok(injected) => injected,
            Err(e) => {
                tracing::warn!("注入项目文档失败: {e}");
                base_system.to_string()
            }
        },
        Err(e) => {
            tracing::warn!("加载项目文档失败: {e}");
            base_system.to_string()
        }
    }
}

#[cfg(feature = "extensions")]
fn load_long_term_content_sync() -> String {
    let Ok(dir) = minicoding_core::paths::memory_dir() else {
        return String::new();
    };
    let path = dir.join("long_term.md");
    match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            tracing::warn!(path = %path, error = %e, "加载 long_term.md 失败");
            String::new()
        }
    }
}

#[cfg(feature = "extensions")]
fn load_identity_content_sync() -> String {
    let Ok(home) = minicoding_core::paths::minicoding_home() else {
        return String::new();
    };
    let path = home.join("IDENTITY.md");
    match std::fs::read_to_string(&path) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => {
            tracing::warn!(path = %path, error = %e, "加载 IDENTITY.md 失败");
            String::new()
        }
    }
}

#[cfg(feature = "extensions")]
fn load_project_doc_sync(workdir: &Utf8PathBuf) -> minicoding_core::prompt::ProjectDoc {
    let repo_root = minicoding_store::find_repo_root(workdir).unwrap_or_else(|| workdir.clone());
    let loader = ProjectDocLoaderImpl::new(repo_root, workdir.clone());
    match loader.load_sync() {
        Ok(content) => {
            let layers = content
                .lines()
                .filter_map(|line| line.strip_prefix("# source: ").map(str::to_string))
                .collect();
            minicoding_core::prompt::ProjectDoc { content, layers }
        }
        Err(e) => {
            tracing::warn!(error = %e, "加载项目文档失败（extensions 路径）");
            minicoding_core::prompt::ProjectDoc::default()
        }
    }
}

/// 构造单个底层 `LlmProvider` 实例（不含故障转移包装）。
fn build_single_provider(
    kind: &str,
    name: Option<String>,
    api_base: &str,
    api_key: &str,
    model: &str,
) -> Result<Arc<dyn LlmProvider>, minicoding_core::model::LlmError> {
    match kind {
        OPENAI_PROVIDER_ID => Ok(Arc::new(OpenAiProvider::with_name(
            name, api_base, api_key, model,
        )?)),
        OPENAI_RESPONSES_PROVIDER_ID => Ok(Arc::new(OpenAiResponsesProvider::with_name(
            name, api_base, api_key, model,
        )?)),
        ANTHROPIC_PROVIDER_ID => Ok(Arc::new(AnthropicProvider::with_name(
            name, api_base, api_key, model,
        )?)),
        OLLAMA_PROVIDER_ID => {
            let resolved_base = if api_base.is_empty() {
                OLLAMA_DEFAULT_API_BASE.to_string()
            } else {
                api_base.to_string()
            };
            Ok(Arc::new(OllamaProvider::with_name(
                name,
                resolved_base,
                model,
            )?))
        }
        other => Err(minicoding_core::model::LlmError::Client {
            status: 400,
            body: format!(
                "未知 provider `{other}`：支持 `openai`/`openai-responses`/`anthropic`/`ollama`"
            ),
        }),
    }
}

/// 根据 `kind` 分派构造主 LLM provider（`openai`/`anthropic`/`ollama`）；
/// 若配置了 `[[provider.fallbacks]]`，自动包裹 [`FallbackProvider`] 提供 429/5xx 无缝故障转移。
///
/// # Errors
/// 未知 provider 或底层 HTTP/分词器初始化失败时返回 `LlmError`。
pub(crate) fn build_main_provider(
    kind: &str,
    cfg: &ProviderConfig,
) -> Result<Arc<dyn LlmProvider>, minicoding_core::model::LlmError> {
    let primary = build_single_provider(
        kind,
        cfg.name.clone(),
        &cfg.api_base,
        &cfg.api_key,
        &cfg.model,
    )?;
    if cfg.fallbacks.is_empty() {
        return Ok(primary);
    }

    let mut chain: Vec<Arc<dyn LlmProvider>> = Vec::with_capacity(cfg.fallbacks.len() + 1);
    let group_id = primary.id().to_string();
    chain.push(primary);
    for fb in &cfg.fallbacks {
        let fb_kind = fb.kind.as_deref().unwrap_or(kind);
        let fb_base = fb.api_base.as_deref().unwrap_or(&cfg.api_base);
        let fb_key = fb.api_key.as_deref().unwrap_or(&cfg.api_key);
        match build_single_provider(fb_kind, fb.name.clone(), fb_base, fb_key, &fb.model) {
            Ok(p) => chain.push(p),
            Err(e) => {
                tracing::warn!(
                    fallback_model = %fb.model,
                    error = %e,
                    "跳过初始化失败的 fallback provider"
                );
            }
        }
    }
    if chain.len() == 1 {
        return Ok(chain.remove(0));
    }
    let fb_provider = FallbackProvider::new(group_id, chain, FallbackConfig::default())?;
    Ok(Arc::new(fb_provider))
}

/// 根据 `[provider.small]` 配置构造小 LLM provider（缺省继承主 `api_base`/`api_key`）。
///
/// # Errors
/// `OpenAiProvider::new` 初始化失败时返回 `LlmError`。
pub(crate) fn build_small_provider(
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

/// 按 `[provider.roles]` 装配 [`RoleRouter`]，未显式配置的角色自动回退至 `default_provider`。
///
/// 每个角色专属 provider 自动继承主 `kind`/`api_base`/`api_key` 并包裹 `RetryProvider`。
#[must_use]
pub(crate) fn build_role_router(
    default_kind: &str,
    cfg: &ProviderConfig,
    default_provider: Arc<dyn LlmProvider>,
    retry_config: &RetryConfig,
) -> RoleRouter {
    let mut router = RoleRouter::new(default_provider);
    for (&role, role_cfg) in &cfg.roles {
        let r_kind = role_cfg.kind.as_deref().unwrap_or(default_kind);
        let r_base = role_cfg.api_base.as_deref().unwrap_or(&cfg.api_base);
        let r_key = role_cfg.api_key.as_deref().unwrap_or(&cfg.api_key);
        match build_single_provider(
            r_kind,
            role_cfg.name.clone(),
            r_base,
            r_key,
            &role_cfg.model,
        ) {
            Ok(p) => {
                let wrapped: Arc<dyn LlmProvider> =
                    Arc::new(RetryProvider::new(p, retry_config.clone()));
                router = router.with_role(role, wrapped);
            }
            Err(e) => {
                tracing::warn!(
                    ?role,
                    role_model = %role_cfg.model,
                    error = %e,
                    "角色 provider 初始化失败，回退至默认主 provider"
                );
            }
        }
    }
    router
}
