//! MCP client 接线：加载三作用域配置 → C-24 project
//! 首次批准 → 启动进程池 → 包装 `McpToolWrapper` 注册进 Runtime。
//!
//! 设计要点：
//! - **异步入口**：`build_runtime` 是同步组装（TUI 跑在 `current_thread` runtime，
//!   不能 `block_in_place`），故拆为 build 后调用的 `attach_mcp_tools(&mut rt)`——
//!   复用 `Runtime::register_dynamic_tool` 既有扩展点（与 plan.exit/task.spawn 同构）；
//! - **best-effort**：配置缺失/解析失败/启动失败仅 warn 跳过，不阻塞会话启动；
//! - **C-24**：project 作用域逐 server 弹窗（复用权限 prompter），批准落
//!   `~/.minicoding/mcp_choices.toml`（0600）；
//! - **C-25**：`trust_read_only_hint` 固定 false（hint 是远端自我声明，
//!   默认按 Command 处理走完整权限链）。

use std::sync::Arc;

use camino::Utf8PathBuf;
use minicoding_core::mcp::{McpClient, ToolHint};
use minicoding_core::paths;
use minicoding_core::policy::PermissionPrompter;
use minicoding_core::runtime::Runtime;
use minicoding_tools::mcp::client::{McpToolWrapper, RmcpClient};
use tracing::warn;

/// 加载配置 → 批准 → 启动 → 注册 MCP 工具到 `rt`（best-effort，见模块文档）。
///
/// # Errors
/// 仅在 `required = true` 的 MCP server 启动失败或动态注册失败时返回错误（非 required 失败在内部已 warn 跳过）。
#[allow(clippy::too_many_lines)]
pub async fn attach_mcp_tools(
    rt: &mut Runtime,
    workdir: &Utf8PathBuf,
    prompter: Arc<dyn PermissionPrompter>,
) -> anyhow::Result<()> {
    let configs = match minicoding_tools::mcp::config::load_all_configs(workdir) {
        Ok(c) => c,
        Err(e) => {
            warn!(error = %e, "mcp: 配置加载失败，跳过 MCP 工具注册");
            return Ok(());
        }
    };
    if configs.is_empty() {
        return Ok(());
    }

    // C-24：project 作用域首次批准（未决策逐个弹窗；Rejected 不再弹）
    // 批准决策经 rt.audit() 落 audit.log（C-24 决策可取证）
    let approved = match paths::mcp_choices_path() {
        Ok(path) => {
            let store = minicoding_tools::mcp::approval::FileChoicesStore::new(path);
            match minicoding_tools::mcp::approval::check_project_scope_approval(
                configs,
                workdir,
                &store,
                prompter.as_ref(),
                Some(rt.audit().as_ref()),
            )
            .await
            {
                Ok(a) => a,
                Err(e) => {
                    warn!(error = %e, "mcp: 批准流程失败，跳过 MCP 工具注册");
                    return Ok(());
                }
            }
        }
        Err(e) => {
            warn!(error = %e, "mcp: 无法确定 mcp_choices.toml 路径，跳过");
            return Ok(());
        }
    };
    if approved.is_empty() {
        return Ok(());
    }

    let client: Arc<dyn McpClient> = Arc::new(RmcpClient::new());
    if let Err(e) = client.start(&approved).await {
        warn!(error = %e, "mcp: required server 启动失败，清理已启动子进程并 fail-closed 中止");
        let _ = client.shutdown().await;
        return Err(anyhow::anyhow!("required MCP server failed to start: {e}"));
    }

    // 健康监督：持有 Weak 引用并监听会话根取消令牌；收到取消时优雅关闭 MCP 连接并释放子进程。
    {
        let weak_client = Arc::downgrade(&client);
        let shutdown = rt.root_cancel_token();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_secs(60));
            tick.tick().await;
            loop {
                tokio::select! {
                    () = shutdown.cancelled() => {
                        if let Some(supervisor_client) = weak_client.upgrade() {
                            let _ = supervisor_client.shutdown().await;
                        }
                        break;
                    }
                    _ = tick.tick() => {
                        let Some(supervisor_client) = weak_client.upgrade() else {
                            break;
                        };
                        if !matches!(supervisor_client.health_check().await, Ok(true)) {
                            warn!("mcp supervisor: 检测到不健康连接，尝试 restart");
                            if let Err(e) = supervisor_client.restart().await {
                                warn!(error = %e, "mcp supervisor restart 失败");
                            }
                        }
                    }
                }
            }
        });
    }

    let hints = client.tool_hints().await;
    let schemas = client.list_tools().await;
    let mut wrappers: Vec<Arc<McpToolWrapper>> = Vec::with_capacity(schemas.len());
    for schema in schemas {
        let Some((server, tool)) = minicoding_tools::mcp::naming::parse_mcp_tool_name(&schema.name)
        else {
            continue;
        };
        let hint = hints
            .get(&schema.name)
            .copied()
            .unwrap_or(ToolHint::Unknown);
        // C-25：trust_read_only_hint 固定 false（自我声明默认不信任）
        wrappers.push(Arc::new(McpToolWrapper::new(
            Arc::clone(&client),
            server.to_string(),
            tool.to_string(),
            schema,
            hint,
            false,
        )));
    }
    let total_mcp_tools = wrappers.len();
    if total_mcp_tools > 0 {
        // 统一注册全部 `mcp__*` 工具进 `ToolRegistry`，交由单一 `tool.search` 按需展开 Schema（RFC-0009），
        // 彻底消除 `mcp.search_tools` / `mcp.call_tool` 双轨延迟发现与重复 BM25 索引。
        for wrapper in wrappers {
            rt.register_dynamic_tool(wrapper);
        }
        tracing::info!(
            servers = approved.len(),
            tools = total_mcp_tools,
            "mcp: 工具已统一注册至 ToolRegistry（由 tool.search 统一按需展开）"
        );
    }
    Ok(())
}
