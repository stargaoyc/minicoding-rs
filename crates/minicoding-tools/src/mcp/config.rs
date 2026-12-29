//! MCP server 配置加载（user/local + project 三作用域）。
//!
//! 从 CLI 迁入：sdk builder 启动序列需要同一
//! 份 `load_all_configs`，单一来源放本 crate；`minicoding mcp list` 复用。
//!
//! 文件布局：
//! - `~/.minicoding/mcp.json`：`{"local": {...}, "user": {...}}`；
//! - `<project>/.minicoding/mcp.json`：`{"servers": {...}}`（入版本控制）。

use minicoding_core::mcp::{McpScope, McpServerConfig};
use minicoding_core::paths;
use serde::Deserialize;

/// 单个 `mcp.json` 配置文件最大允许字节数（256 KiB，C-07 防恶意仓库超大配置文件 OOM）。
const MAX_MCP_CONFIG_BYTES: u64 = 256 * 1024;

/// 安全读取 `mcp.json`：拒绝文件或其 `.minicoding` 父目录为符号链接（C-03），并强制 256 KiB 体积上限（C-07）。
fn read_mcp_config_safe(
    path: &camino::Utf8Path,
) -> Result<Option<String>, minicoding_core::model::McpError> {
    let std_path = path.as_std_path();
    if let Some(parent) = std_path.parent()
        && let Ok(pmeta) = std::fs::symlink_metadata(parent)
        && pmeta.file_type().is_symlink()
    {
        return Err(minicoding_core::model::McpError::Config(format!(
            "拒绝读取符号链接目录下的 MCP 配置: {path}"
        )));
    }
    let meta = match std::fs::symlink_metadata(std_path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(minicoding_core::model::McpError::Config(format!(
                "读取 {path} 元数据失败: {e}"
            )));
        }
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(minicoding_core::model::McpError::Config(format!(
            "拒绝读取符号链接或非常规文件 MCP 配置: {path}"
        )));
    }
    if meta.len() > MAX_MCP_CONFIG_BYTES {
        return Err(minicoding_core::model::McpError::Config(format!(
            "MCP 配置 {path} 超过 {MAX_MCP_CONFIG_BYTES} 字节安全上限（{} 字节）",
            meta.len()
        )));
    }
    let text = minicoding_core::util::read_file_strict_bounded_utf8(
        std_path,
        usize::try_from(MAX_MCP_CONFIG_BYTES).unwrap_or(256 * 1024),
    )
    .map_err(|e| minicoding_core::model::McpError::Config(format!("读取 {path} 失败: {e}")))?;
    Ok(Some(text))
}

/// 加载所有作用域的 MCP server 配置（user + local + project）。
///
/// # Errors
/// 配置文件存在但读取/解析失败、为符号链接或超限时返回 `McpError::Config`；文件不存在视为空配置。
pub fn load_all_configs(
    project_root: &camino::Utf8PathBuf,
) -> Result<Vec<McpServerConfig>, minicoding_core::model::McpError> {
    let mut configs = Vec::new();

    // user/local：~/.minicoding/mcp.json
    if let Ok(user_mcp_path) = paths::minicoding_home() {
        let user_mcp_file = user_mcp_path.join("mcp.json");
        if let Some(text) = read_mcp_config_safe(&user_mcp_file)? {
            let file: UserMcpFile = serde_json::from_str(&text).map_err(|e| {
                minicoding_core::model::McpError::Config(format!("解析 {user_mcp_file} 失败: {e}"))
            })?;
            for mut cfg in file.local.servers {
                cfg.scope = McpScope::Local;
                configs.push(cfg);
            }
            for mut cfg in file.user.servers {
                cfg.scope = McpScope::User;
                configs.push(cfg);
            }
        }
    }

    // project：.minicoding/mcp.json
    let project_mcp_file = project_root.join(".minicoding").join("mcp.json");
    if let Some(text) = read_mcp_config_safe(&project_mcp_file)? {
        let file: ProjectMcpFile = serde_json::from_str(&text).map_err(|e| {
            minicoding_core::model::McpError::Config(format!("解析 {project_mcp_file} 失败: {e}"))
        })?;
        for mut cfg in file.servers.servers {
            cfg.scope = McpScope::Project;
            configs.push(cfg);
        }
    }

    Ok(configs)
}

/// user/local 作用域配置文件结构。
#[derive(Deserialize)]
struct UserMcpFile {
    #[serde(default)]
    local: ScopeServers,
    #[serde(default)]
    user: ScopeServers,
}

/// project 作用域配置文件结构。
#[derive(Deserialize)]
struct ProjectMcpFile {
    #[serde(default)]
    servers: ScopeServers,
}

#[derive(Default, Deserialize)]
struct ScopeServers {
    #[serde(default)]
    servers: Vec<McpServerConfig>,
}
