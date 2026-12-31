//! Provider、PromptPipeline 与 Hook 装配原语（自 `builder.rs` 拆分，供 CLI/SDK/Server 复用）。

use camino::Utf8PathBuf;
use minicoding_core::config::{ProviderConfig, SmallProviderConfig};
use minicoding_core::hooks::HookRegistry;
use minicoding_core::model::SessionId;
use minicoding_core::provider::LlmProvider;
use minicoding_core::sandbox::{SandboxDriver, SandboxPolicy};
use minicoding_core::storage::AuditSink;
use minicoding_providers::{
    FallbackConfig, FallbackProvider, OPENAI_RESPONSES_PROVIDER_ID, OpenAiProvider,
    OpenAiResponsesProvider, PROVIDER_ID as OPENAI_PROVIDER_ID, RetryConfig, RetryProvider,
    RoleRouter,
};
use minicoding_store::{AutoMemory, ProjectDocLoaderImpl, inject_project_doc_sync};
use std::sync::Arc;

/// 构造带审计与 OS 沙箱的 `HookRegistry`（供 CLI/SDK/Server 单一装配根复用，恒常启用）。
#[must_use]
pub fn build_hook_registry_with_audit(
    cfg: &minicoding_core::config::HooksConfig,
    sandbox_pair: Option<&(Arc<dyn SandboxDriver>, SandboxPolicy)>,
    audit: Arc<dyn AuditSink>,
) -> Option<Arc<dyn HookRegistry>> {
    Some(Arc::new(
        minicoding_core::hooks::build_registry_from_config(cfg, sandbox_pair.map(|(d, p)| (d, p)))
            .with_audit(audit),
    ) as Arc<dyn HookRegistry>)
}

/// 构造标准 `PromptPipeline` 与 `PromptContext` 模板（恒常启用，供 CLI/SDK/Server 复用）。
///
/// 采用 2 层记忆与规则架构：
/// - Layer 1（项目规则）：`AGENTS.md` 分层文档（`ProjectRulesContributor`）与路径作用域规则（`ScopedRulesContributor`）；
/// - Layer 2（统一实时记忆与会话进度）：`AutoMemoryContributor` 直连 SQLite `auto_memories` + FTS5 检索，
///   搭配 `ProgressContributor` 直连会话级 `TaskStore`（SQLite `session_tasks`），不向工作区写入 `.minicoding/progress.md`。
#[must_use]
pub fn build_prompt_pipeline(
    workdir: &Utf8PathBuf,
    auto_memory: Arc<AutoMemory>,
    skill_store: &Arc<dyn minicoding_core::skill::SkillStore>,
    storage_bundle: &minicoding_store::StorageBundle,
) -> Option<(
    Arc<minicoding_core::prompt::PromptPipeline>,
    minicoding_core::prompt::PromptContext,
)> {
    Some(build_prompt_pipeline_with_progress(
        workdir,
        auto_memory,
        skill_store,
        storage_bundle,
        Arc::new(minicoding_core::prompt::contributors::ProgressContributor::new()),
    ))
}

/// 构造带共享 [`minicoding_core::prompt::contributors::ProgressContributor`] 句柄的 `PromptPipeline`，
/// 便于调用方在构建出 `Runtime` 与 `SqliteTaskStore` 后原地绑定当前会话任务存储。
#[must_use]
pub(crate) fn build_prompt_pipeline_with_progress(
    workdir: &Utf8PathBuf,
    auto_memory: Arc<AutoMemory>,
    skill_store: &Arc<dyn minicoding_core::skill::SkillStore>,
    storage_bundle: &minicoding_store::StorageBundle,
    progress_contrib: Arc<minicoding_core::prompt::contributors::ProgressContributor>,
) -> (
    Arc<minicoding_core::prompt::PromptPipeline>,
    minicoding_core::prompt::PromptContext,
) {
    let project_rules = load_project_doc_sync(workdir);
    let identity = load_identity_content_sync();
    let ctx_template =
        minicoding_core::prompt::PromptContext::new(SessionId::new(), workdir.clone())
            .with_project_rules(minicoding_core::prompt::ProjectDoc {
                content: project_rules.content,
                layers: project_rules.layers,
            })
            .with_skills(skill_store.list_skills());
    let mut contributors = minicoding_core::prompt::builtin_contributors(&identity);
    let mut auto_contrib = minicoding_store::auto_contributor::AutoMemoryContributor::new(
        auto_memory,
        minicoding_store::auto_contributor::DEFAULT_MAX_CHARS,
    );
    if let Some(sqlite) = storage_bundle.sqlite_store() {
        auto_contrib = auto_contrib.with_sqlite_store(sqlite);
    }
    contributors.push(Arc::new(auto_contrib));
    contributors.push(Arc::new(
        minicoding_core::prompt::contributors::ScopedRulesContributor,
    ));
    contributors.push(progress_contrib);
    let pipeline = Arc::new(minicoding_core::prompt::PromptPipeline::with_contributors(
        contributors,
    ));
    (pipeline, ctx_template)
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

/// `IDENTITY.md` 最大读取上限（64 KiB，防异常大文件或符号链接触发 OOM/越界读，C-03/C-07）。
const MAX_IDENTITY_BYTES: usize = 64 * 1024;

fn load_identity_content_sync() -> String {
    let Ok(home) = minicoding_core::paths::minicoding_home() else {
        return String::new();
    };
    let path = home.join("IDENTITY.md");
    load_identity_from_path(path.as_std_path())
}

fn load_identity_from_path(path: &std::path::Path) -> String {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return String::new(),
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "读取 IDENTITY.md 元数据失败");
            return String::new();
        }
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        tracing::warn!(
            path = %path.display(),
            "拒绝加载符号链接或非普通文件 IDENTITY.md（C-03）"
        );
        return String::new();
    }
    match minicoding_core::util::read_file_bounded_utf8(path, MAX_IDENTITY_BYTES) {
        Ok(content) => content,
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "加载 IDENTITY.md 失败");
            String::new()
        }
    }
}

/// 解析派生 provider（fallback / small / role）的有效 API key：
/// 当未显式配置 `override_key` 且 `effective_base` 指向本机环回端点而主端点为远端云服务时，
/// 返回空串，绝不将云端 `OPENAI_API_KEY` 外发至本机环回模型服务（C-04）。
fn resolve_derived_api_key<'a>(
    override_key: Option<&'a str>,
    effective_base: &str,
    main_base: &str,
    main_key: &'a str,
) -> &'a str {
    if let Some(k) = override_key {
        return k;
    }
    if minicoding_providers::is_loopback_api_base(effective_base)
        && !minicoding_providers::is_loopback_api_base(main_base)
    {
        return "";
    }
    main_key
}

pub(crate) fn load_project_doc_sync(workdir: &Utf8PathBuf) -> minicoding_core::prompt::ProjectDoc {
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

/// 构造单个底层 `LlmProvider` 实例（纯 `OpenAI` 协议栈：`/v1/chat/completions` 与 `/v1/responses`）。
fn build_single_provider(
    kind: &str,
    name: Option<String>,
    api_base: &str,
    api_key: &str,
    model: &str,
    supports_vision: Option<bool>,
) -> Result<Arc<dyn LlmProvider>, minicoding_core::model::LlmError> {
    match kind {
        OPENAI_PROVIDER_ID => Ok(Arc::new(
            OpenAiProvider::with_name(name, api_base, api_key, model)?
                .with_supports_vision(supports_vision),
        )),
        OPENAI_RESPONSES_PROVIDER_ID => Ok(Arc::new(
            OpenAiResponsesProvider::with_name(name, api_base, api_key, model)?
                .with_supports_vision(supports_vision),
        )),
        other => Err(minicoding_core::model::LlmError::Client {
            status: 400,
            body: format!(
                "不支持的 provider 协议 `{other}`：已统一为纯 OpenAI 协议栈（支持 `openai` 或 `openai-responses`；本地兼容网关请配置 `default = \"openai\"` 与对应的 `api_base`）"
            ),
        }),
    }
}

/// 根据 `kind` 分派构造主 LLM provider（`openai` / `openai-responses`）；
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
        cfg.supports_vision,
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
        let fb_key =
            resolve_derived_api_key(fb.api_key.as_deref(), fb_base, &cfg.api_base, &cfg.api_key);
        match build_single_provider(
            fb_kind,
            fb.name.clone(),
            fb_base,
            fb_key,
            &fb.model,
            cfg.supports_vision,
        ) {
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
    let api_base = small_cfg.api_base.as_deref().unwrap_or(&main_cfg.api_base);
    let api_key = resolve_derived_api_key(
        small_cfg.api_key.as_deref(),
        api_base,
        &main_cfg.api_base,
        &main_cfg.api_key,
    );
    OpenAiProvider::new(api_base, api_key, &small_cfg.model)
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
        let r_key = resolve_derived_api_key(
            role_cfg.api_key.as_deref(),
            r_base,
            &cfg.api_base,
            &cfg.api_key,
        );
        match build_single_provider(
            r_kind,
            role_cfg.name.clone(),
            r_base,
            r_key,
            &role_cfg.model,
            cfg.supports_vision,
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

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;

    #[test]
    fn resolve_derived_api_key_strips_cloud_key_for_loopback_override() {
        assert_eq!(
            resolve_derived_api_key(
                None,
                "http://127.0.0.1:11434/v1",
                "https://api.openai.com/v1",
                "sk-cloud-secret"
            ),
            ""
        );
        assert_eq!(
            resolve_derived_api_key(
                None,
                "https://api.openai.com/v1",
                "https://api.openai.com/v1",
                "sk-cloud-secret"
            ),
            "sk-cloud-secret"
        );
        assert_eq!(
            resolve_derived_api_key(
                Some("sk-local-explicit"),
                "http://127.0.0.1:11434/v1",
                "https://api.openai.com/v1",
                "sk-cloud-secret"
            ),
            "sk-local-explicit"
        );
    }

    #[test]
    fn load_identity_from_path_caps_size_safely() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let p = tmp.path().join("IDENTITY.md");
        std::fs::write(&p, "A".repeat(MAX_IDENTITY_BYTES + 1024)).expect("write");
        let loaded = load_identity_from_path(&p);
        assert_eq!(loaded.len(), MAX_IDENTITY_BYTES);
    }
}
