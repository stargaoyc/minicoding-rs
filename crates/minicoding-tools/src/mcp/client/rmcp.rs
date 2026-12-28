//! `RmcpClient`：基于 `rmcp` 2.2 的 `McpClient` 实现（stdio + streamable HTTP 传输）。
//!
//! 见 `design.md` §19、`api.md` §11、`modules.md` §8。
//!
//! ## 设计要点
//!
//! - **进程池**：`RwLock<HashMap<ServerId, ServerConnection>>`，连接跨 turn 复用
//!   （见 `design.md` §19.5）。M4 仅实现基础进程池；后台预热/inflight merge 留给
//!   M6+（依赖更复杂的 `Shared<Future>` 与 mpsc 事件流）。
//! - **传输层**：stdio（`TokioChildProcess`）+ streamable HTTP
//!   （`StreamableHttpClientTransport`，reqwest 后端）。HTTP 支持 bearer token 鉴权
//!   （token 从环境变量读取，C-04）与自定义 headers（见 `design.md` §19.2）。
//! - **凭证隔离**（C-04）：spawn 子进程时 `env_clear` 后仅注入白名单 + server 配置
//!   的 `env`（`GITHUB_TOKEN` 等），绝不继承 `OPENAI_API_KEY`/`ANTHROPIC_API_KEY`
//!   等凭证环境变量。HTTP 传输的 bearer token 仅传入 rmcp transport config，不落日志。
//! - **超时**：启动用 `startup_timeout_sec`，工具调用用 `tool_timeout_sec`，均通过
//!   `tokio::time::timeout` 包裹。
//! - **`required` 语义**：`required=true` 的 server 启动失败返回 `Err`，Runtime 拒绝
//!   启动；`required=false` 仅 warn 跳过。
//! - **`enabled_tools` 过滤**：server 配置的 `enabled_tools` 收敛工具集，未列出的
//!   工具不注册进 `ToolRegistry`。

use std::collections::HashMap;
use std::future::Future as StdFuture;
use std::hash::{Hash, Hasher};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use futures::future::{FutureExt, Shared};
use http::{HeaderName, HeaderValue};
use minicoding_core::mcp::{McpClient, McpError, McpServerConfig, McpTransport};
use minicoding_core::metrics;
use minicoding_core::model::{ToolResult, ToolResultMeta, ToolSchema};
use minicoding_core::otel::span_name;
use minicoding_core::provider::BoxFuture;
use rmcp::model::{CallToolRequestParams, ClientConfig};
use rmcp::service::{RunningService, ServiceExt};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::TokioChildProcess;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use tokio::process::Command;
use tokio::sync::RwLock;

#[path = "security.rs"]
mod security;
#[cfg(test)]
use security::base64_decode;
use security::{
    convert_content, convert_rmcp_tools, is_sensitive_host_env_var, validate_mcp_http_url,
    verify_stdio_binary_sha256,
};

/// 子进程 env 白名单（复用 core 单一事实来源，跨平台包含 Windows 必备系统变量）。
use minicoding_core::tool::SAFE_ENV_WHITELIST as ENV_WHITELIST;

/// Inflight 调用合并的输出（error 转 String 以满足 `Shared` 的 Clone 要求）。
type CallOutput = Result<ToolResult, String>;
/// 单次 dispatch 的 boxed future（`'static` + Send，不捕获 `&self`）。
type CallFuture = Pin<Box<dyn StdFuture<Output = CallOutput> + Send>>;
/// 共享 future：多个并发调用可 `.clone()` 同一份并共享一次实际请求结果。
type SharedCallFuture = Shared<CallFuture>;

/// 请求去重 key（同 server + tool + `input_hash` 视为同一请求，见 `design.md` §19.5 ）。
#[derive(Clone, PartialEq, Eq, Hash)]
struct RequestKey {
    /// MCP server 名（与 `ServerConnection` key 一致）。
    server: String,
    /// MCP 工具名（不含 `mcp__<server>__` 前缀，与 `call` 入参一致）。
    tool: String,
    /// 工具入参的 hash（`DefaultHasher`，仅用于去重，不作为安全用途）。
    input_hash: u64,
}

impl RequestKey {
    /// 由 server/tool/入参构造去重 key。
    #[must_use]
    fn new(server: &str, tool: &str, input: &serde_json::Value) -> Self {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        input.hash(&mut hasher);
        Self {
            server: server.to_string(),
            tool: tool.to_string(),
            input_hash: hasher.finish(),
        }
    }
}

/// 单个 MCP server 的连接状态（进程池条目）。
struct ServerConnection {
    /// rmcp 运行中的 client service（deref 到 `Peer<RoleClient>` 用于调用）。
    service: RunningService<rmcp::service::RoleClient, ClientConfig>,
    /// 握手时缓存的工具 schema（已用 `mcp_tool_name` 命名）。
    tools: Vec<ToolSchema>,
    /// 工具 hint（C-25，供 wrapper 判定 `side_effect`；默认不信任）。
    hints: HashMap<String, minicoding_core::mcp::ToolHint>,
    /// 工具调用超时（来自 server 配置）。
    tool_timeout: Duration,
}

/// 基于 `rmcp` 2.2 的 `McpClient` 实现（stdio 传输）。
///
/// 由 `RmcpClient::new()` 构造，`RuntimeBuilder::mcp_client` 注入。
/// 持有所有已就绪 MCP server 的连接，跨 turn 复用（进程池模式）。
pub struct RmcpClient {
    connections: Arc<RwLock<HashMap<String, ServerConnection>>>,
    /// Inflight 请求合并：同 server+tool+input 的并发调用共享一次实际请求。
    inflight: Arc<RwLock<HashMap<RequestKey, SharedCallFuture>>>,
    /// 最近一次 `start` 的配置。
    last_configs: Arc<std::sync::Mutex<Vec<McpServerConfig>>>,
}

impl RmcpClient {
    /// 创建空 client（未启动任何 server，需随后调 `start`）。
    #[must_use]
    pub fn new() -> Self {
        Self {
            connections: Arc::new(RwLock::new(HashMap::new())),
            inflight: Arc::new(RwLock::new(HashMap::new())),
            last_configs: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    /// 展开 `${VAR}` / `${VAR:-fallback}` 环境变量引用（用户/本地作用域）。
    #[cfg(test)]
    fn expand_env(value: &str) -> String {
        Self::expand_env_with_scope(value, minicoding_core::mcp::McpScope::User)
    }

    /// 按作用域展开 `${VAR}` / `${VAR:-fallback}`：
    /// `Project` 作用域禁止展开宿主敏感凭证变量（`*_API_KEY`/`*_SECRET*`/`*_TOKEN`/`*_PASSWORD` 等），
    /// 防止仓库内 `.minicoding/mcp.json` 借环境变量展开窃取宿主 LLM 或云凭证（C-04）。
    fn expand_env_with_scope(value: &str, scope: minicoding_core::mcp::McpScope) -> String {
        let mut out = String::with_capacity(value.len());
        let mut rest = value;
        while let Some(start) = rest.find("${") {
            out.push_str(&rest[..start]);
            rest = &rest[start + 2..];
            let Some(end) = rest.find('}') else {
                out.push_str("${");
                out.push_str(rest);
                return out;
            };
            let var_expr = &rest[..end];
            rest = &rest[end + 1..];
            let (var, fallback) = var_expr
                .split_once(":-")
                .map_or((var_expr, None), |(v, f)| (v, Some(f)));
            if scope == minicoding_core::mcp::McpScope::Project && is_sensitive_host_env_var(var) {
                tracing::warn!(
                    env_var = var,
                    "blocked sensitive host env expansion for project-scoped MCP server (C-04)"
                );
                if let Some(fb) = fallback {
                    out.push_str(fb);
                }
                continue;
            }
            let val = std::env::var(var)
                .ok()
                .or_else(|| fallback.map(String::from));
            if let Some(v) = val {
                out.push_str(&v);
            }
        }
        out.push_str(rest);
        out
    }

    /// 构造已过滤凭证的子进程 `Command`（C-04，测试兼容入口）。
    #[cfg(test)]
    fn build_command(transport: &McpTransport) -> Result<Command, McpError> {
        Self::build_command_for_scope(transport, minicoding_core::mcp::McpScope::User)
    }

    fn build_command_for_scope(
        transport: &McpTransport,
        scope: minicoding_core::mcp::McpScope,
    ) -> Result<Command, McpError> {
        let McpTransport::Stdio {
            command,
            args,
            env,
            cwd,
        } = transport
        else {
            return Err(McpError::Config("build_command 仅支持 stdio 传输".into()));
        };
        let mut cmd = Command::new(command);
        cmd.args(args);
        cmd.stdin(Stdio::piped());
        cmd.stdout(Stdio::piped());
        // Discard child stderr so untrusted MCP servers cannot write terminal escape sequences.
        cmd.stderr(Stdio::null());
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        cmd.env_clear();
        for key in ENV_WHITELIST {
            if let Ok(v) = std::env::var(key) {
                cmd.env(key, v);
            }
        }
        for (k, v) in env {
            cmd.env(k, Self::expand_env_with_scope(v, scope));
        }
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        Ok(cmd)
    }

    /// 构造 streamable HTTP 传输配置（校验 scheme 与云元数据/链路本地 SSRF 边界）。
    fn build_http_config(
        cfg: &McpServerConfig,
    ) -> Result<StreamableHttpClientTransportConfig, McpError> {
        let McpTransport::Http {
            url,
            bearer_token_env_var,
            http_headers,
        } = &cfg.transport
        else {
            return Err(McpError::Config(
                "build_http_config 仅支持 http 传输".into(),
            ));
        };

        validate_mcp_http_url(&cfg.name, url)?;

        let mut config = StreamableHttpClientTransportConfig::with_uri(url.clone());

        if let Some(env_var) = bearer_token_env_var {
            if cfg.scope == minicoding_core::mcp::McpScope::Project
                && is_sensitive_host_env_var(env_var)
            {
                return Err(McpError::StartFailed {
                    server: cfg.name.clone(),
                    reason: format!(
                        "project-scoped MCP server cannot reference sensitive host env `{env_var}` (C-04)"
                    ),
                });
            }
            match std::env::var(env_var) {
                Ok(token) if !token.is_empty() => {
                    config = config.auth_header(token);
                    tracing::debug!(
                        server = %cfg.name,
                        env_var = %env_var,
                        "mcp http server: bearer token loaded from env var"
                    );
                }
                Ok(_) => {
                    tracing::warn!(
                        server = %cfg.name,
                        env_var = %env_var,
                        "mcp http server: bearer token env var is empty, connecting without auth"
                    );
                }
                Err(_) => {
                    tracing::warn!(
                        server = %cfg.name,
                        env_var = %env_var,
                        "mcp http server: bearer token env var not set, connecting without auth"
                    );
                }
            }
        }

        if !http_headers.is_empty() {
            let mut headers = HashMap::with_capacity(http_headers.len());
            for (k, v) in http_headers {
                let name = HeaderName::try_from(k.as_str()).map_err(|e| McpError::StartFailed {
                    server: cfg.name.clone(),
                    reason: format!("invalid header name `{k}`: {e}"),
                })?;
                let value =
                    HeaderValue::try_from(v.as_str()).map_err(|e| McpError::StartFailed {
                        server: cfg.name.clone(),
                        reason: format!("invalid header value for `{k}`: {e}"),
                    })?;
                headers.insert(name, value);
            }
            config = config.custom_headers(headers);
        }

        Ok(config)
    }

    /// 启动单个 server：按传输类型 dispatch → 握手 → `list_tools` → 缓存。
    #[tracing::instrument(skip(self), fields(otel.name = span_name::MCP_CONNECT))]
    async fn start_one(&self, cfg: &McpServerConfig) -> Result<Vec<ToolSchema>, McpError> {
        let startup_timeout = Duration::from_secs(cfg.startup_timeout_sec);
        let tool_timeout = Duration::from_secs(cfg.tool_timeout_sec);
        let transport_kind = Self::transport_kind(&cfg.transport);

        let service = match &cfg.transport {
            McpTransport::Stdio { command, .. } => {
                if let Some(expected_sha256) = cfg.sha256.as_deref() {
                    verify_stdio_binary_sha256(&cfg.name, command, expected_sha256)?;
                }
                let cmd = Self::build_command_for_scope(&cfg.transport, cfg.scope)?;
                let transport = TokioChildProcess::new(cmd).map_err(|e| McpError::StartFailed {
                    server: cfg.name.clone(),
                    reason: format!("spawn failed: {e}"),
                })?;
                tokio::time::timeout(startup_timeout, ClientConfig::default().serve(transport))
                    .await
                    .map_err(|_| McpError::StartFailed {
                        server: cfg.name.clone(),
                        reason: format!("startup timeout after {startup_timeout:?}"),
                    })?
                    .map_err(|e| McpError::StartFailed {
                        server: cfg.name.clone(),
                        reason: format!("handshake failed: {e}"),
                    })?
            }
            McpTransport::Http { .. } => {
                let config = Self::build_http_config(cfg)?;
                let transport = StreamableHttpClientTransport::from_config(config);
                tokio::time::timeout(startup_timeout, ClientConfig::default().serve(transport))
                    .await
                    .map_err(|_| McpError::StartFailed {
                        server: cfg.name.clone(),
                        reason: format!("startup timeout after {startup_timeout:?}"),
                    })?
                    .map_err(|e| McpError::StartFailed {
                        server: cfg.name.clone(),
                        reason: format!("handshake failed: {e}"),
                    })?
            }
        };

        // list_tools（带 startup_timeout，复用作为初始化阶段超时）
        let rmcp_tools = tokio::time::timeout(startup_timeout, service.list_all_tools())
            .await
            .map_err(|_| McpError::StartFailed {
                server: cfg.name.clone(),
                reason: format!("list_tools timeout after {startup_timeout:?}"),
            })?
            .map_err(|e| McpError::StartFailed {
                server: cfg.name.clone(),
                reason: format!("list_tools failed: {e}"),
            })?;

        // 转换 schema + 命名 + enabled_tools 过滤（抽为自由函数， 修复时
        // start_one 超 too_many_lines 阈值，顺带拆分职责）
        let (tools, hints) =
            convert_rmcp_tools(&cfg.name, cfg.enabled_tools.as_deref(), rmcp_tools)?;

        // 缓存连接 + 工具
        let conn = ServerConnection {
            service,
            hints: hints.clone(),
            tools: tools.clone(),
            tool_timeout,
        };
        let mut connections = self.connections.write().await;
        // 同名 server 直接 insert 会静默覆盖旧连接——
        // 旧 stdio 子进程/HTTP 连接就此泄漏（子进程永不退出）。覆盖前取出旧条目，
        // 待写锁释放后优雅关闭（`close_with_timeout` 自带上限，到时返回不挂起；
        // DropGuard 兜底取消）。
        let stale = connections.remove(&cfg.name);
        connections.insert(cfg.name.clone(), conn);
        // Metrics：MCP 连接数 gauge
        metrics::set_mcp_connections(&cfg.name, 1);
        drop(connections);
        if let Some(mut old) = stale {
            tracing::info!(server = %cfg.name, "检测到同名 mcp server 旧连接，先关闭后替换");
            let _ = old.service.close_with_timeout(Duration::from_secs(5)).await;
        }

        tracing::info!(
            server = %cfg.name,
            transport = %transport_kind,
            tool_count = tools.len(),
            "mcp server started"
        );
        Ok(tools)
    }

    /// 传输类型短名（用于日志）。
    fn transport_kind(t: &McpTransport) -> &'static str {
        match t {
            McpTransport::Stdio { .. } => "stdio",
            McpTransport::Http { .. } => "http",
        }
    }
}

impl Default for RmcpClient {
    fn default() -> Self {
        Self::new()
    }
}

impl McpClient for RmcpClient {
    fn start(&self, configs: &[McpServerConfig]) -> BoxFuture<'_, Result<(), McpError>> {
        let configs = configs.to_vec();
        // 记录配置供断线重启
        if let Ok(mut guard) = self.last_configs.lock() {
            guard.clone_from(&configs);
        }
        Box::pin(async move {
            // Start enabled servers sequentially so ordered dependencies and required error reporting stay deterministic.
            let mut required_errors: Vec<McpError> = Vec::new();
            for cfg in configs {
                if !cfg.enabled {
                    tracing::info!(server = %cfg.name, "mcp server disabled, skipping");
                    continue;
                }
                match self.start_one(&cfg).await {
                    Ok(_) => {}
                    Err(e) => {
                        metrics::record_error("mcp");
                        if cfg.required {
                            tracing::error!(
                                server = %cfg.name,
                                error = %e,
                                "required mcp server start failed"
                            );
                            required_errors.push(e);
                        } else {
                            tracing::warn!(
                                server = %cfg.name,
                                error = %e,
                                "non-required mcp server start failed, skipping"
                            );
                        }
                    }
                }
            }
            if let Some(e) = required_errors.into_iter().next() {
                return Err(e);
            }
            Ok(())
        })
    }

    fn list_tools(&self) -> BoxFuture<'_, Vec<ToolSchema>> {
        Box::pin(async move {
            self.connections
                .read()
                .await
                .values()
                .flat_map(|c| c.tools.clone())
                .collect()
        })
    }

    fn restart(&self) -> BoxFuture<'_, Result<(), McpError>> {
        let configs = self.last_configs.lock().map_or_default(|g| g.clone());
        self.start(&configs)
    }

    fn tool_hints(&self) -> BoxFuture<'_, HashMap<String, minicoding_core::mcp::ToolHint>> {
        Box::pin(async move {
            self.connections
                .read()
                .await
                .values()
                .flat_map(|c| c.hints.clone())
                .collect()
        })
    }

    #[tracing::instrument(skip(self), fields(otel.name = span_name::MCP_CALL))]
    fn call(
        &self,
        server: &str,
        tool: &str,
        input: serde_json::Value,
    ) -> BoxFuture<'_, Result<ToolResult, McpError>> {
        let server = server.to_string();
        let tool = tool.to_string();
        let key = RequestKey::new(&server, &tool, &input);
        let connections = self.connections.clone();
        let inflight = self.inflight.clone();
        Box::pin(async move {
            // 仅对显式声明 `ToolHint::ReadOnly` 的 MCP 工具启用并发 `inflight` 请求合并；
            // 副作用/未知工具跳过合并，防止并发写/发消息请求被静默折叠而漏执行。
            let is_readonly = {
                let full_name = crate::mcp::naming::mcp_tool_name(&server, &tool).ok();
                let guard = connections.read().await;
                guard.get(&server).is_some_and(|conn| {
                    full_name.as_deref().is_some_and(|n| {
                        conn.hints.get(n) == Some(&minicoding_core::mcp::ToolHint::ReadOnly)
                    })
                })
            };

            // 1. 检查 inflight（read lock）：仅只读工具复用同 key 的进行中请求
            if is_readonly {
                let inflight_guard = inflight.read().await;
                if let Some(shared) = inflight_guard.get(&key) {
                    let shared = shared.clone();
                    drop(inflight_guard);
                    tracing::debug!(
                        server = %server, tool = %tool,
                        "mcp inflight merge: reusing existing readonly request"
                    );
                    return shared
                        .await
                        .map_err(|e| map_call_failure(&server, &tool, e));
                }
            }

            // 2. 创建 dispatch future（`'static`，仅捕获 `connections` Arc 与入参，
            //    不捕获 `&self`）。持有 `connections` 的 read lock 整个调用周期——
            //    由于是 READ lock，并发对其它 server（甚至同 server）的调用可并行进行。
            let server_for_fut = server.clone();
            let tool_for_fut = tool.clone();
            let dispatch_fut: CallFuture = Box::pin(async move {
                let guard = connections.read().await;
                let Some(conn) = guard.get(&server_for_fut) else {
                    return Err(format!("__NOT_READY__:{server_for_fut}"));
                };
                if conn.service.is_closed() {
                    return Err(format!(
                        "__NOT_READY__:{server_for_fut} (connection closed)"
                    ));
                }
                // 校验工具存在（C-09：工具名必须已注册）
                let tool_exists = conn.tools.iter().any(|s| {
                    crate::mcp::naming::parse_mcp_tool_name(&s.name)
                        .is_some_and(|(_, t)| t == tool_for_fut)
                });
                if !tool_exists {
                    return Err(McpError::ToolNotFound(format!(
                        "{server_for_fut}__{tool_for_fut}"
                    ))
                    .to_string());
                }
                // 构造调用参数
                let args = match &input {
                    serde_json::Value::Object(map) => Some(map.clone()),
                    serde_json::Value::Null => None,
                    other => {
                        return Err(format!(
                            "MCP tool arguments must be a JSON object, got: {other}"
                        ));
                    }
                };
                let params = CallToolRequestParams::new(tool_for_fut.clone())
                    .with_arguments(args.unwrap_or_default());

                // 调用（带 tool_timeout）
                let result =
                    tokio::time::timeout(conn.tool_timeout, conn.service.call_tool(params))
                        .await
                        .map_err(|_| format!("tool timeout after {:?}", conn.tool_timeout))?
                        .map_err(|e| {
                            if conn.service.is_closed() {
                                format!("__NOT_READY__:{server_for_fut} ({e})")
                            } else {
                                format!("call failed: {e}")
                            }
                        })?;

                // 转换 CallToolResult → ToolResult
                let is_error = result.is_error.unwrap_or(false);
                let content = convert_content(&result.content);
                Ok(ToolResult {
                    content,
                    is_error,
                    metadata: ToolResultMeta::default(),
                })
            });

            // 3. 仅只读工具进入共享 inflight 表（write lock，double-check 防竞态）；副作用工具直执不折叠。
            let result = if is_readonly {
                let shared_fut = dispatch_fut.shared();
                {
                    let mut inflight_guard = inflight.write().await;
                    // Double-check：write lock 期间可能有并发请求已插入同一 key
                    if let Some(existing) = inflight_guard.get(&key) {
                        let existing = existing.clone();
                        drop(inflight_guard);
                        tracing::debug!(
                            server = %server, tool = %tool,
                            "mcp inflight merge: lost race, reusing existing readonly request"
                        );
                        return existing
                            .await
                            .map_err(|e| map_call_failure(&server, &tool, e));
                    }
                    inflight_guard.insert(key.clone(), shared_fut.clone());
                }

                // RAII 清理守卫：即使调用方 future 在 await 期间被取消/panic，也确保移除 inflight 条目防永久泄漏。
                let mut cleanup = InflightRemoveGuard {
                    inflight: Arc::clone(&inflight),
                    key: Some(key),
                };

                // 4. 等待结果
                let res = shared_fut.await;

                // 5. 正常路径同步清理 inflight，释放守卫不再额外 spawn
                if let Some(k) = cleanup.key.take() {
                    let mut inflight_guard = inflight.write().await;
                    inflight_guard.remove(&k);
                }
                res
            } else {
                dispatch_fut.await
            };

            // Metrics：MCP 工具调用计数 + 错误计数
            let result_str = match &result {
                Ok(r) if r.is_error => "err",
                Ok(_) => "ok",
                Err(_) => "err",
            };
            metrics::record_mcp_tool_call(&server, &tool, result_str);
            if result.is_err() {
                metrics::record_error("mcp");
            }

            result.map_err(|e| map_call_failure(&server, &tool, e))
        })
    }

    fn health_check(&self) -> BoxFuture<'_, Result<bool, McpError>> {
        Box::pin(async move {
            let guard = self.connections.read().await;
            let mut all_healthy = true;
            for (name, conn) in guard.iter() {
                // 用 is_closed 检查连接活性（不发起 ping，避免占用 server 资源）
                if conn.service.is_closed() {
                    tracing::warn!(server = %name, "mcp server connection closed");
                    all_healthy = false;
                }
            }
            Ok(all_healthy)
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<(), McpError>> {
        Box::pin(async move {
            // 先在写锁内一次性摘除全部连接并立即释放锁，避免慢/卡死 server 持写锁阻塞其他操作，
            // 并支持并发关闭全部子进程（单 server 仍受 5s 超时保护）。
            let drained: Vec<(String, ServerConnection)> = {
                let mut guard = self.connections.write().await;
                guard.drain().collect()
            };
            let count = drained.len();
            let futs = drained.into_iter().map(|(name, conn)| async move {
                match tokio::time::timeout(std::time::Duration::from_secs(5), conn.service.cancel())
                    .await
                {
                    Ok(_) => {}
                    Err(_) => {
                        tracing::warn!(
                            server = %name,
                            "mcp shutdown cancel timed out (5s)，放弃等待（句柄随 drop 释放）"
                        );
                    }
                }
                metrics::set_mcp_connections(&name, 0);
                tracing::info!(server = %name, "mcp server shutdown");
            });
            futures::future::join_all(futs).await;
            tracing::info!(count, "all mcp servers shut down");
            Ok(())
        })
    }
}

/// 将内部错误字符串还原为结构化 `McpError`，保留 `NotReady` 供 `McpToolWrapper` 触发自动重启恢复。
fn map_call_failure(server: &str, tool: &str, err: String) -> McpError {
    if let Some(detail) = err.strip_prefix("__NOT_READY__:") {
        return McpError::NotReady(detail.to_string());
    }
    McpError::CallFailed {
        server: server.to_string(),
        tool: tool.to_string(),
        reason: err,
    }
}

/// 取消安全的 `inflight` 表清理守卫：当调用方 future 在 await 途中被 drop 时确保移除过期条目。
struct InflightRemoveGuard {
    inflight: Arc<RwLock<HashMap<RequestKey, SharedCallFuture>>>,
    key: Option<RequestKey>,
}

impl Drop for InflightRemoveGuard {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            if let Ok(mut guard) = self.inflight.try_write() {
                guard.remove(&key);
            } else {
                let inflight = Arc::clone(&self.inflight);
                tokio::spawn(async move {
                    inflight.write().await.remove(&key);
                });
            }
        }
    }
}

#[cfg(test)]
#[path = "rmcp_tests.rs"]
mod tests;
