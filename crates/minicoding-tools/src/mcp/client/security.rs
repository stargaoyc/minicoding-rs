//! MCP Client 安全校验、SHA-256 供应链锁定与 `rmcp` 内容块转换（自 `rmcp.rs` 拆分）。

use minicoding_core::mcp::McpError;
use minicoding_core::model::{ToolContent, ToolSchema};
use rmcp::model::ContentBlock;
use std::collections::HashMap;

/// Return true if an environment variable name looks like a host secret/credential.
pub(super) fn is_sensitive_host_env_var(var: &str) -> bool {
    let upper = var.trim().to_ascii_uppercase();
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
            | "DATABASE_URL"
            | "REDIS_URL"
    ) || upper.starts_with("MINICODING_")
        || upper.ends_with("_API_KEY")
        || upper.ends_with("_SECRET")
        || upper.ends_with("_SECRET_KEY")
        || upper.ends_with("_ACCESS_KEY")
        || upper.ends_with("_PRIVATE_KEY")
        || upper.ends_with("_PASSWORD")
        || upper.ends_with("_TOKEN")
        || upper.ends_with("_CREDENTIAL")
        || upper.ends_with("_CREDENTIALS")
}

/// 校验嵌入或直连的 IPv4 地址是否属于云元数据 / 链路本地 / 未指定 / 多播禁区（放行本机开发回环与私网服务）。
fn is_blocked_mcp_ipv4(v4: std::net::Ipv4Addr) -> bool {
    v4.is_link_local() || v4.is_unspecified() || v4.is_multicast() || v4.octets()[0] == 0
}

/// 校验 IPv6 地址（含 IPv4-mapped / IPv4-compatible / NAT64 / 6to4 / Teredo 隧道封装）是否命中 MCP HTTP SSRF 禁区。
fn is_blocked_mcp_ipv6(v6: std::net::Ipv6Addr) -> bool {
    if let Some(v4) = v6.to_ipv4_mapped() {
        return is_blocked_mcp_ipv4(v4);
    }
    let segs = v6.segments();
    // IPv4-compatible IPv6 (`::a.b.c.d`, `::/96` excluding `::` and `::1`)
    if segs[0..6] == [0, 0, 0, 0, 0, 0] && !(segs[6] == 0 && segs[7] <= 1) {
        let v4 = std::net::Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xff) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xff) as u8,
        );
        return is_blocked_mcp_ipv4(v4);
    }
    // NAT64 (`64:ff9b::/96`)
    if segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2..6] == [0, 0, 0, 0] {
        let v4 = std::net::Ipv4Addr::new(
            (segs[6] >> 8) as u8,
            (segs[6] & 0xff) as u8,
            (segs[7] >> 8) as u8,
            (segs[7] & 0xff) as u8,
        );
        return is_blocked_mcp_ipv4(v4);
    }
    // 6to4 (`2002::/16`)
    if segs[0] == 0x2002 {
        let v4 = std::net::Ipv4Addr::new(
            (segs[1] >> 8) as u8,
            (segs[1] & 0xff) as u8,
            (segs[2] >> 8) as u8,
            (segs[2] & 0xff) as u8,
        );
        return is_blocked_mcp_ipv4(v4);
    }
    // Teredo (`2001::/32`) — embedded client IPv4 is bitwise inverted in segs[6..8]
    if segs[0] == 0x2001 && segs[1] == 0x0000 {
        let hi = !segs[6];
        let lo = !segs[7];
        let v4 = std::net::Ipv4Addr::new(
            (hi >> 8) as u8,
            (hi & 0xff) as u8,
            (lo >> 8) as u8,
            (lo & 0xff) as u8,
        );
        return is_blocked_mcp_ipv4(v4);
    }
    // 阻止未指定地址、多播、链路本地（fe80::/10）及 AWS IMDSv2 IPv6 元数据端点（fd00:ec2::254）。
    let is_aws_imds_v6 = segs == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254];
    v6.is_unspecified() || v6.is_multicast() || (segs[0] & 0xffc0) == 0xfe80 || is_aws_imds_v6
}

/// Validate MCP HTTP transport URI: allow `http`/`https` (including localhost/private
/// dev servers), while blocking non-HTTP schemes and cloud metadata / link-local / multicast /
/// unspecified IPs (including IPv6 tunneling encodings).
pub(super) fn validate_mcp_http_url(server: &str, url: &str) -> Result<(), McpError> {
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
            std::net::IpAddr::V4(v4) => is_blocked_mcp_ipv4(v4),
            std::net::IpAddr::V6(v6) => is_blocked_mcp_ipv6(v6),
        };
        if blocked {
            return Err(McpError::StartFailed {
                server: server.to_string(),
                reason: format!(
                    "SSRF blocked for MCP HTTP URL `{url}` (link-local/unspecified/multicast)"
                ),
            });
        }
    }
    Ok(())
}

/// 将 rmcp 工具列表转换为 minicoding `(schemas, hints)`。
pub(super) fn convert_rmcp_tools(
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

/// 转换 rmcp `Vec<ContentBlock>` → minicoding `ToolContent`。
pub(super) fn convert_content(blocks: &[ContentBlock]) -> ToolContent {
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
            let data = base64_decode(&img.data).unwrap_or_else(|| img.data.as_bytes().to_vec());
            ToolContent::Image {
                mime: img.mime_type.clone(),
                data,
            }
        }
        ContentBlock::Audio(a) => ToolContent::Text(format!(
            "[audio content: mime={}, bytes={}]",
            a.mime_type,
            base64_decode(&a.data).map_or(a.data.len(), |v| v.len())
        )),
        ContentBlock::Resource(r) => ToolContent::Text(format!("{:?}", r.resource)),
        ContentBlock::ResourceLink(r) => ToolContent::Text(format!("resource: {}", r.uri)),
        _ => ToolContent::Text(format!("[unknown content: {block:?}]")),
    }
}

/// MCP wire format 的 base64 解码（按 `STANDARD` → `URL_SAFE` → `NO_PAD` 依次回退）。
pub(super) fn base64_decode(s: &str) -> Option<Vec<u8>> {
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
pub(super) fn verify_stdio_binary_sha256(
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
