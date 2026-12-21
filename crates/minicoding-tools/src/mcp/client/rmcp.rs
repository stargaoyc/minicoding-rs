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
use minicoding_core::model::{ToolContent, ToolResult, ToolResultMeta, ToolSchema};
use minicoding_core::otel::span_name;
use minicoding_core::provider::BoxFuture;
use rmcp::model::{CallToolRequestParams, ClientConfig, ContentBlock};
use rmcp::service::{RunningService, ServiceExt};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::TokioChildProcess;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use tokio::process::Command;
use tokio::sync::RwLock;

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

    /// 构造已过滤凭证的子进程 `Command`（C-04）。
    #[cfg_attr(not(test), allow(dead_code))]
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

/// Return true if an environment variable name looks like a host secret/credential.
fn is_sensitive_host_env_var(var: &str) -> bool {
    let upper = var.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "OPENAI_API_KEY"
            | "ANTHROPIC_API_KEY"
            | "MINICODING_AUTH_TOKEN"
            | "AWS_SECRET_ACCESS_KEY"
            | "AWS_SESSION_TOKEN"
            | "AWS_ACCESS_KEY_ID"
            | "GITHUB_TOKEN"
            | "GH_TOKEN"
    ) || upper.ends_with("_API_KEY")
        || upper.ends_with("_SECRET")
        || upper.ends_with("_SECRET_KEY")
        || upper.ends_with("_ACCESS_KEY")
        || upper.ends_with("_PRIVATE_KEY")
        || upper.ends_with("_PASSWORD")
        || upper.ends_with("_TOKEN")
}

/// Validate MCP HTTP transport URI: allow `http`/`https` (including localhost/private
/// dev servers), while blocking non-HTTP schemes and cloud metadata / link-local / unspecified IPs.
fn validate_mcp_http_url(server: &str, url: &str) -> Result<(), McpError> {
    let uri: http::Uri = url.parse().map_err(|e| McpError::StartFailed {
        server: server.to_string(),
        reason: format!("invalid MCP HTTP URL `{url}`: {e}"),
    })?;
    match uri.scheme_str() {
        Some(s) if s.eq_ignore_ascii_case("http") || s.eq_ignore_ascii_case("https") => {}
        other => {
            return Err(McpError::StartFailed {
                server: server.to_string(),
                reason: format!("unsupported MCP HTTP scheme `{other:?}` (only http/https)"),
            });
        }
    }
    let Some(raw_host) = uri.host() else {
        return Err(McpError::StartFailed {
            server: server.to_string(),
            reason: format!("MCP HTTP URL missing host: `{url}`"),
        });
    };
    let host = raw_host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw_host);
    let lower_host = host.to_ascii_lowercase();
    if matches!(
        lower_host.as_str(),
        "metadata.google.internal" | "metadata.goog" | "instance-data"
    ) || lower_host.ends_with(".metadata.google.internal")
    {
        return Err(McpError::StartFailed {
            server: server.to_string(),
            reason: format!("SSRF blocked for MCP HTTP URL `{url}` (cloud metadata host)"),
        });
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        let blocked = match ip {
            std::net::IpAddr::V4(v4) => {
                v4.is_link_local() || v4.is_unspecified() || v4.octets()[0] == 0
            }
            std::net::IpAddr::V6(v6) => {
                if let Some(v4) = v6.to_ipv4_mapped() {
                    v4.is_link_local() || v4.is_unspecified() || v4.octets()[0] == 0
                } else {
                    // 阻止未指定地址、链路本地（fe80::/10）及 AWS IMDSv2 IPv6 元数据端点（fd00:ec2::254）。
                    let segs = v6.segments();
                    let is_aws_imds_v6 = segs == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254];
                    v6.is_unspecified() || (segs[0] & 0xffc0) == 0xfe80 || is_aws_imds_v6
                }
            }
        };
        if blocked {
            return Err(McpError::StartFailed {
                server: server.to_string(),
                reason: format!("SSRF blocked for MCP HTTP URL `{url}` (link-local/unspecified)"),
            });
        }
    }
    Ok(())
}

/// 将 rmcp 工具列表转换为 minicoding `(schemas, hints)`。
fn convert_rmcp_tools(
    server_name: &str,
    enabled_tools: Option<&[String]>,
    rmcp_tools: Vec<rmcp::model::Tool>,
) -> Result<
    (
        Vec<ToolSchema>,
        HashMap<String, minicoding_core::mcp::ToolHint>,
    ),
    McpError,
> {
    let tools_with_hints: Vec<(ToolSchema, minicoding_core::mcp::ToolHint)> = rmcp_tools
        .into_iter()
        .filter(|t| enabled_tools.is_none_or(|list| list.iter().any(|n| n == &t.name)))
        .map(|t| {
            let name = crate::mcp::naming::mcp_tool_name(server_name, &t.name)
                .map_err(|e| McpError::Config(format!("tool name `{}` invalid: {e}", t.name)));
            let annotations = t.annotations.clone().unwrap_or_default();
            let hint = match (annotations.read_only_hint, annotations.destructive_hint) {
                (Some(true), _) => minicoding_core::mcp::ToolHint::ReadOnly,
                (_, Some(true)) => minicoding_core::mcp::ToolHint::Destructive,
                _ => minicoding_core::mcp::ToolHint::Unknown,
            };
            name.map(|full_name| {
                (
                    ToolSchema {
                        name: full_name,
                        description: t.description.as_deref().unwrap_or("").to_string(),
                        input_schema: serde_json::Value::Object(t.input_schema.as_ref().clone()),
                    },
                    hint,
                )
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let hints: HashMap<String, minicoding_core::mcp::ToolHint> = tools_with_hints
        .iter()
        .map(|(sc, h)| (sc.name.clone(), *h))
        .collect();
    let tools: Vec<ToolSchema> = tools_with_hints.into_iter().map(|(s, _)| s).collect();
    Ok((tools, hints))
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
            // 1. 检查 inflight（read lock）：已有同 key 的进行中请求则共享其结果
            {
                let inflight_guard = inflight.read().await;
                if let Some(shared) = inflight_guard.get(&key) {
                    let shared = shared.clone();
                    drop(inflight_guard);
                    tracing::debug!(
                        server = %server, tool = %tool,
                        "mcp inflight merge: reusing existing request"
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

            // 3. 共享化并插入 inflight（write lock，double-check 防竞态）
            let shared_fut = dispatch_fut.shared();
            {
                let mut inflight_guard = inflight.write().await;
                // Double-check：write lock 期间可能有并发请求已插入同一 key
                if let Some(existing) = inflight_guard.get(&key) {
                    let existing = existing.clone();
                    drop(inflight_guard);
                    tracing::debug!(
                        server = %server, tool = %tool,
                        "mcp inflight merge: lost race, reusing existing request"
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
            let result = shared_fut.await;

            // 5. 正常路径同步清理 inflight，释放守卫不再额外 spawn
            if let Some(k) = cleanup.key.take() {
                let mut inflight_guard = inflight.write().await;
                inflight_guard.remove(&k);
            }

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
            let mut guard = self.connections.write().await;
            let count = guard.len();
            for (name, conn) in guard.drain() {
                // RunningService::cancel 返回一个 Future（消费 self），故 drain 而非 iter。
                // await 它以驱动关闭协议（发送 shutdown notification + 等待 peer 退出）。
                // rmcp 的 cancel→close 会 await 后台任务
                // **无超时**——stdout 迟迟不关闭的 server 使 shutdown 永久挂起且
                // 持写锁阻塞后续所有调用（start_one 的 stale 连接路径已正确用
                // close_with_timeout(5s)）。此处同样套 5s 超时：超时后放弃等待，
                // 子进程句柄随 service drop 释放（TokioChildProcess kill on drop）。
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
                tracing::info!(server = %name, "mcp server shutdown");
            }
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

/// 转换 rmcp `Vec<ContentBlock>` → minicoding `ToolContent`。
fn convert_content(blocks: &[ContentBlock]) -> ToolContent {
    if blocks.is_empty() {
        return ToolContent::Text(String::new());
    }
    if blocks.len() == 1 {
        return convert_one(&blocks[0]);
    }
    ToolContent::Mixed(blocks.iter().map(convert_one).collect())
}

fn convert_one(block: &ContentBlock) -> ToolContent {
    match block {
        ContentBlock::Text(t) => ToolContent::Text(t.text.clone()),
        ContentBlock::Image(img) => {
            // base64 解码（best effort，失败则原样保留 base64 字符串）
            let data = base64_decode(&img.data).unwrap_or_else(|| img.data.as_bytes().to_vec());
            ToolContent::Image {
                mime: img.mime_type.clone(),
                data,
            }
        }
        ContentBlock::Audio(a) => {
            // Audio 块此前被转成 `ToolContent::Image`
            // （mime 标签与数据错配，provider 按 image 渲染失败或误报）。多数
            // LLM 不支持音频输入，转 Text 元数据表示（含 mime 与字节数），
            // 既不谎报类型也不丢数据。
            ToolContent::Text(format!(
                "[audio content: mime={}, bytes={}]",
                a.mime_type,
                base64_decode(&a.data).map_or(a.data.len(), |v| v.len())
            ))
        }
        ContentBlock::Resource(r) => {
            // 嵌入资源转文本表示
            ToolContent::Text(format!("{:?}", r.resource))
        }
        ContentBlock::ResourceLink(r) => ToolContent::Text(format!("resource: {}", r.uri)),
        // ContentBlock 标记 #[non_exhaustive]，未来新增变体走兜底
        _ => ToolContent::Text(format!("[unknown content: {block:?}]")),
    }
}

/// MCP wire format 的 base64 解码（以 `base64` crate 替换
/// 手写实现，见 tech-stack.md 依赖治理）。
///
/// MCP 规范要求 RFC 4648 标准 base64；对端实现偶有 URL-safe alphabet 或缺省
/// padding 的变体，故按 `STANDARD` → `URL_SAFE` → `NO_PAD` 变体依次回退，保持与
/// 原手写实现（同时接受两种 alphabet、忽略 padding）相当的宽容度。
fn base64_decode(s: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;
    [
        &base64::engine::general_purpose::STANDARD,
        &base64::engine::general_purpose::URL_SAFE,
        &base64::engine::general_purpose::STANDARD_NO_PAD,
        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
    ]
    .into_iter()
    .find_map(|engine| engine.decode(s).ok())
}

/// 解析 stdio MCP 命令对应的实际可执行文件路径（支持绝对/相对路径与 `PATH` 搜索）。
fn resolve_command_binary_path(command: &str) -> Option<std::path::PathBuf> {
    let raw = std::path::Path::new(command);
    if raw.components().count() > 1 || raw.is_absolute() {
        return raw.is_file().then(|| raw.to_path_buf());
    }
    let path_var = std::env::var_os("PATH")?;
    #[cfg(windows)]
    let exts: Vec<String> = std::env::var("PATHEXT")
        .unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".to_string())
        .split(';')
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(command);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        {
            for ext in &exts {
                let with_ext = dir.join(format!("{command}{ext}"));
                if with_ext.is_file() {
                    return Some(with_ext);
                }
            }
        }
    }
    None
}

/// 供应链完整性守卫：在启动 stdio MCP server 前校验可执行文件的 SHA-256 摘要（fail-closed）。
fn verify_stdio_binary_sha256(
    server: &str,
    command: &str,
    expected_raw: &str,
) -> Result<(), McpError> {
    use sha2::{Digest, Sha256};
    use std::io::Read as _;

    let expected = expected_raw
        .trim()
        .strip_prefix("sha256:")
        .unwrap_or(expected_raw.trim())
        .to_ascii_lowercase();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(McpError::StartFailed {
            server: server.to_string(),
            reason: format!(
                "invalid sha256 pin `{expected_raw}`: expected 64 hex characters (optional `sha256:` prefix)"
            ),
        });
    }

    let bin_path = resolve_command_binary_path(command).ok_or_else(|| McpError::StartFailed {
        server: server.to_string(),
        reason: format!("unable to resolve MCP binary `{command}` for SHA-256 verification"),
    })?;
    let mut file = std::fs::File::open(&bin_path).map_err(|e| McpError::StartFailed {
        server: server.to_string(),
        reason: format!("failed to open MCP binary `{}`: {e}", bin_path.display()),
    })?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = file.read(&mut buf).map_err(|e| McpError::StartFailed {
            server: server.to_string(),
            reason: format!("failed to hash MCP binary `{}`: {e}", bin_path.display()),
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual = format!("{:x}", hasher.finalize());
    if actual != expected {
        return Err(McpError::StartFailed {
            server: server.to_string(),
            reason: format!(
                "MCP binary SHA-256 mismatch for `{}`: expected {expected}, got {actual}",
                bin_path.display()
            ),
        });
    }
    Ok(())
}

#[cfg(test)]
#[path = "rmcp_tests.rs"]
mod tests;
