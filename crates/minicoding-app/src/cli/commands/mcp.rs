//! `minicoding mcp list/approve/reset-project-choices` 子命令。
//!
//! 管理已配置的 MCP server 与 project 作用域批准状态（C-24）。不构建 `Runtime`，
//! 直接读取 `mcp.json` 配置文件与 `mcp_choices.toml` 批准库。
//!
//! ## 配置文件位置
//!
//! - `~/.minicoding/mcp.json`：user/local 作用域 server；
//! - `.minicoding/mcp.json`：project 作用域 server（仓库根，入版本控制）。
//!
//! ## 配置格式（JSON）
//!
//! `~/.minicoding/mcp.json`：
//! ```json
//! {
//!   "user": {
//!     "servers": [
//!       { "name": "github", "transport": { "transport": "stdio", "command": "npx", "args": ["-y", "@mcp/server-github"], "env": {} } }
//!     ]
//!   },
//!   "local": {
//!     "servers": [
//!       { "name": "filesystem", "transport": { "transport": "stdio", "command": "npx", "args": ["-y", "@mcp/server-fs"], "env": {} } }
//!     ]
//!   }
//! }
//! ```
//!
//! `.minicoding/mcp.json`：
//! ```json
//! {
//!   "servers": {
//!     "servers": [
//!       { "name": "db", "transport": { "transport": "stdio", "command": "node", "args": ["db-server.js"], "env": {} } }
//!     ]
//!   }
//! }
//! ```

use std::collections::HashMap;
use std::io::IsTerminal;

use anyhow::{Context, Result};
use camino::Utf8PathBuf;
use clap::{Args, Subcommand};
use minicoding_core::mcp::{McpScope, McpTransport};
use minicoding_core::paths;

/// `mcp` 顶层子命令。
#[derive(Args, Debug)]
pub struct McpCommand {
    #[command(subcommand)]
    pub action: McpAction,
}

/// `mcp` 子命令动作。
#[derive(Subcommand, Debug)]
pub enum McpAction {
    /// 列出所有已配置的 MCP server 及其批准状态。
    List,
    /// 批准 project 作用域 server（写入 `mcp_choices.toml`）。
    Approve {
        /// 待批准的 server 名称。
        server: String,
    },
    /// 拒绝 project 作用域 server（写入 `mcp_choices.toml`）。
    Reject {
        /// 待拒绝的 server 名称。
        server: String,
    },
    /// 重置当前项目的所有 MCP 批准记录。
    ResetProjectChoices,
}

/// 执行 `mcp` 子命令。
///
/// # Errors
/// 配置文件读取/解析失败、choices 文件读写失败时返回错误。
pub fn run_mcp_command(cmd: &McpCommand, workdir: &str) -> Result<()> {
    let project_root = Utf8PathBuf::from(workdir)
        .canonicalize_utf8()
        .unwrap_or_else(|_| Utf8PathBuf::from(workdir));

    let choices_path = paths::mcp_choices_path().context("无法确定 mcp_choices.toml 路径")?;
    let store = minicoding_tools::mcp::FileChoicesStore::new(choices_path);

    // 单次加载全部作用域配置（复用至 list 与 project 作用域校验，避免重复 IO 与孤儿批准记录）。
    let configs = minicoding_tools::mcp::load_all_configs(&project_root)?;

    match &cmd.action {
        McpAction::List => list_servers(&project_root, &configs, &store),
        McpAction::Approve { server } => {
            ensure_project_scope_server(&configs, server)?;
            minicoding_tools::mcp::set_project_approval(
                &project_root,
                server,
                minicoding_tools::mcp::ApprovalState::Approved,
                &store,
            )
            .context("写入批准状态失败")?;
            println!("已批准 project server: {server}");
            Ok(())
        }
        McpAction::Reject { server } => {
            ensure_project_scope_server(&configs, server)?;
            minicoding_tools::mcp::set_project_approval(
                &project_root,
                server,
                minicoding_tools::mcp::ApprovalState::Rejected,
                &store,
            )
            .context("写入拒绝状态失败")?;
            println!("已拒绝 project server: {server}");
            Ok(())
        }
        McpAction::ResetProjectChoices => {
            minicoding_tools::mcp::reset_project_choices(&project_root, &store)
                .context("重置批准记录失败")?;
            println!("已重置项目 {project_root} 的所有 MCP 批准记录");
            Ok(())
        }
    }
}

/// 校验目标 server 存在于当前项目的 `.minicoding/mcp.json`（`McpScope::Project`），
/// 防止对不存在或 `user`/`local` 作用域 server 写入永远不会生效的孤儿项目批准记录。
fn ensure_project_scope_server(
    configs: &[minicoding_core::mcp::McpServerConfig],
    server: &str,
) -> Result<()> {
    let matching: Vec<_> = configs.iter().filter(|c| c.name == server).collect();
    if matching.is_empty() {
        anyhow::bail!(
            "server `{server}` 不在任何 MCP 配置中（~/.minicoding/mcp.json 或 \
             .minicoding/mcp.json）。请检查名字或先用 `minicoding mcp list` 确认"
        );
    }
    if !matching.iter().any(|c| c.scope == McpScope::Project) {
        anyhow::bail!(
            "server `{server}` 属于 user/local 作用域，无需也不支持 project 级批准（仅 .minicoding/mcp.json 中的 project server 需要 approve/reject）"
        );
    }
    Ok(())
}

/// 列出所有已配置 server 及批准状态。
fn list_servers(
    project_root: &Utf8PathBuf,
    configs: &[minicoding_core::mcp::McpServerConfig],
    store: &minicoding_tools::mcp::FileChoicesStore,
) -> Result<()> {
    // 加载 project 批准状态
    let project_choices: HashMap<String, minicoding_tools::mcp::ApprovalState> =
        minicoding_tools::mcp::list_project_choices(project_root, store)
            .context("读取批准状态失败")?
            .into_iter()
            .collect();

    if configs.is_empty() {
        println!("（暂无已配置的 MCP server）");
        return Ok(());
    }

    let is_tty = std::io::stdout().is_terminal();
    if is_tty {
        println!(
            "{:<20}  {:<8}  {:<10}  {:<10}  TRANSPORT",
            "NAME", "SCOPE", "ENABLED", "APPROVAL"
        );
        println!("{}", "-".repeat(78));
    }

    for cfg in configs {
        let scope = match cfg.scope {
            McpScope::Local => "local",
            McpScope::User => "user",
            McpScope::Project => "project",
        };
        let enabled = if cfg.enabled { "yes" } else { "no" };
        let approval = match cfg.scope {
            McpScope::Project => project_choices
                .get(&cfg.name)
                .map_or("pending", |s| match s {
                    minicoding_tools::mcp::ApprovalState::Approved => "approved",
                    minicoding_tools::mcp::ApprovalState::Rejected => "rejected",
                }),
            _ => "n/a",
        };
        let transport = transport_summary(&cfg.transport);

        if is_tty {
            println!(
                "{:<20}  {:<8}  {:<10}  {:<10}  {}",
                cfg.name, scope, enabled, approval, transport
            );
        } else {
            println!(
                "{}\t{}\t{}\t{}\t{}",
                cfg.name, scope, enabled, approval, transport
            );
        }
    }
    println!();
    println!("共 {} 个 server", configs.len());
    Ok(())
}

/// 传输协议摘要（用于 list 输出；经 C-04 脱敏防命令行参数或 URL 凭证泄露至终端/CI 日志）。
fn transport_summary(t: &McpTransport) -> String {
    let raw = match t {
        McpTransport::Stdio { command, args, .. } => {
            if args.is_empty() {
                format!("stdio: {command}")
            } else {
                format!("stdio: {command} {}", args.join(" "))
            }
        }
        McpTransport::Http { url, .. } => format!("http: {}", redact_url_credentials(url)),
    };
    minicoding_core::policy::redact(&raw)
}

/// 遮罩 HTTP(S) URL 中的 `userinfo@` 与敏感 query 参数（`token`/`key`/`secret`/`password`/`auth`）。
fn redact_url_credentials(url: &str) -> String {
    let mut s = url.to_string();
    if let Some(scheme_end) = s.find("://") {
        let auth_start = scheme_end + 3;
        let rest = &s[auth_start..];
        let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let authority = &rest[..auth_end];
        if let Some(at_pos) = authority.rfind('@') {
            s.replace_range(auth_start..auth_start + at_pos, "[REDACTED]");
        }
    }
    if let Some(q_pos) = s.find('?') {
        let (prefix, query_and_frag) = s.split_at(q_pos + 1);
        let (query, frag) = match query_and_frag.find('#') {
            Some(f) => (&query_and_frag[..f], &query_and_frag[f..]),
            None => (query_and_frag, ""),
        };
        let redacted_pairs: Vec<String> = query
            .split('&')
            .map(|pair| {
                if let Some((k, _)) = pair.split_once('=') {
                    let kl = k.to_ascii_lowercase();
                    if kl.contains("token")
                        || kl.contains("key")
                        || kl.contains("secret")
                        || kl.contains("password")
                        || kl.contains("auth")
                    {
                        return format!("{k}=[REDACTED]");
                    }
                }
                pair.to_string()
            })
            .collect();
        return format!("{prefix}{}{frag}", redacted_pairs.join("&"));
    }
    s
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;

    #[test]
    fn transport_summary_redacts_url_userinfo_query_and_cli_tokens() {
        let http = McpTransport::Http {
            url: "https://alice:supersecret@mcp.example.com/sse?api_key=abc123&mode=read"
                .to_string(),
            bearer_token_env_var: None,
            http_headers: HashMap::new(),
        };
        let out_http = transport_summary(&http);
        assert!(!out_http.contains("supersecret"), "{out_http}");
        assert!(!out_http.contains("abc123"), "{out_http}");
        assert!(out_http.contains("mode=read"), "{out_http}");

        let stdio = McpTransport::Stdio {
            command: "npx".to_string(),
            args: vec!["--token=sk-1234567890abcdef1234567890abcdef".to_string()],
            env: HashMap::new(),
            cwd: None,
        };
        let out_stdio = transport_summary(&stdio);
        assert!(
            !out_stdio.contains("sk-1234567890abcdef1234567890abcdef"),
            "{out_stdio}"
        );
    }
}
