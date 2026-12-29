//! Agent 侧 LSP 只读工具组（`lsp.diagnostics` / `lsp.definition` / `lsp.references` / `lsp.symbols`）。

use super::manager::{LspClientManager, format_diagnostics};
use crate::util::resolve_path;
use minicoding_core::model::{SideEffect, ToolError, ToolResult, ToolSchema};
use minicoding_core::provider::BoxFuture;
use minicoding_core::tool::{Tool, ToolContext, ToolRegistry};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

const MAX_TOOL_DIAGNOSTICS: usize = 50;

/// `lsp.diagnostics`：获取指定文件的语言服务器编译/类型诊断。
pub struct LspDiagnosticsTool {
    manager: Arc<LspClientManager>,
    schema: ToolSchema,
}

impl LspDiagnosticsTool {
    /// 构造 `lsp.diagnostics` 工具。
    #[must_use]
    pub fn new(manager: Arc<LspClientManager>) -> Self {
        Self {
            manager,
            schema: ToolSchema {
                name: "lsp.diagnostics".into(),
                description: "查询指定源码文件的 LSP 编译与类型诊断（错误/警告及精确行列号）。"
                    .into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "工作区内源码文件路径" }
                    },
                    "required": ["path"]
                }),
            },
        }
    }
}

impl Tool for LspDiagnosticsTool {
    fn name(&self) -> &'static str {
        "lsp.diagnostics"
    }
    fn schema(&self) -> &ToolSchema {
        &self.schema
    }
    fn side_effect(&self) -> SideEffect {
        SideEffect::None
    }
    fn execute(
        &self,
        input: Value,
        ctx: &ToolContext,
    ) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
        let manager = Arc::clone(&self.manager);
        let workdir = ctx.workdir.clone();
        let max_output_bytes = ctx.max_output_bytes;
        let canceller = ctx.canceller.clone();
        Box::pin(async move {
            let raw_path = input
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| ToolError::InvalidInput("missing required field `path`".into()))?;
            let path = resolve_path(&workdir, raw_path)?;
            let diags = tokio::select! {
                () = canceller.cancelled() => return Err(ToolError::Cancelled),
                res = manager.diagnostics_for_file(&workdir, &path, Duration::from_millis(300)) => res,
            };
            if diags.is_empty() {
                return Ok(ToolResult::ok_text(format!(
                    "no LSP diagnostics for {raw_path}"
                )));
            }
            let rendered = format_diagnostics(&diags, MAX_TOOL_DIAGNOSTICS);
            // C-04 / C-07：对诊断文本脱敏并按 `max_output_bytes` 有界截断。
            let safe_rendered = minicoding_core::policy::redact(&rendered);
            let (text, truncated) = crate::util::truncate_output(safe_rendered, max_output_bytes);
            let bytes = text.len();
            let mut res = ToolResult::ok_text(text);
            res.metadata.truncated = truncated;
            res.metadata.bytes = bytes;
            Ok(res)
        })
    }
}

/// `lsp.definition`：跳转到指定行列符号的定义位置。
pub struct LspDefinitionTool {
    manager: Arc<LspClientManager>,
    schema: ToolSchema,
}

impl LspDefinitionTool {
    /// 构造 `lsp.definition` 工具。
    #[must_use]
    pub fn new(manager: Arc<LspClientManager>) -> Self {
        Self {
            manager,
            schema: ToolSchema {
                name: "lsp.definition".into(),
                description: "跳转到指定行列符号的定义位置（1-based 行列号）。".into(),
                input_schema: position_schema(),
            },
        }
    }
}

impl Tool for LspDefinitionTool {
    fn name(&self) -> &'static str {
        "lsp.definition"
    }
    fn schema(&self) -> &ToolSchema {
        &self.schema
    }
    fn side_effect(&self) -> SideEffect {
        SideEffect::None
    }
    fn execute(
        &self,
        input: Value,
        ctx: &ToolContext,
    ) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
        let manager = Arc::clone(&self.manager);
        let workdir = ctx.workdir.clone();
        let max_output_bytes = ctx.max_output_bytes;
        let canceller = ctx.canceller.clone();
        Box::pin(async move {
            let (raw_path, line, character) = parse_position_input(&input)?;
            let path = resolve_path(&workdir, &raw_path)?;
            let lsp_res = tokio::select! {
                () = canceller.cancelled() => return Err(ToolError::Cancelled),
                res = manager.definition(&workdir, &path, line, character) => res,
            };
            if let Some(res) = lsp_res {
                Ok(finalize_lsp_json(res, max_output_bytes))
            } else {
                // 外部 LSP 不可用时无缝回退至纯 Rust 增量符号索引，形成离线/零配置符号跳转闭环
                let wd = workdir.clone();
                let p = path.clone();
                let fallback = tokio::select! {
                    () = canceller.cancelled() => return Err(ToolError::Cancelled),
                    res = tokio::task::spawn_blocking(move || {
                        let ident = crate::symbol_index::identifier_at_position(&p, line, character)?;
                        let defs = crate::symbol_index::find_definitions(&wd, &ident, 10);
                        (!defs.is_empty()).then(|| {
                            json!({
                                "source": "builtin_symbol_index_fallback",
                                "symbol": ident,
                                "definitions": defs,
                            })
                        })
                    }) => res.ok().flatten(),
                };
                match fallback {
                    Some(res) => Ok(finalize_lsp_json(res, max_output_bytes)),
                    None => Ok(ToolResult::ok_text(format!(
                        "LSP definition unavailable for {raw_path}:{line}:{character} (also checked builtin symbol index; try `repo.map` with `action: \"search\"`)"
                    ))),
                }
            }
        })
    }
}

/// `lsp.references`：查找指定行列符号在工作区内的全部引用。
pub struct LspReferencesTool {
    manager: Arc<LspClientManager>,
    schema: ToolSchema,
}

impl LspReferencesTool {
    /// 构造 `lsp.references` 工具。
    #[must_use]
    pub fn new(manager: Arc<LspClientManager>) -> Self {
        Self {
            manager,
            schema: ToolSchema {
                name: "lsp.references".into(),
                description: "查找指定行列符号在工作区内的全部引用（1-based 行列号）。".into(),
                input_schema: position_schema(),
            },
        }
    }
}

impl Tool for LspReferencesTool {
    fn name(&self) -> &'static str {
        "lsp.references"
    }
    fn schema(&self) -> &ToolSchema {
        &self.schema
    }
    fn side_effect(&self) -> SideEffect {
        SideEffect::None
    }
    fn execute(
        &self,
        input: Value,
        ctx: &ToolContext,
    ) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
        let manager = Arc::clone(&self.manager);
        let workdir = ctx.workdir.clone();
        let max_output_bytes = ctx.max_output_bytes;
        let canceller = ctx.canceller.clone();
        Box::pin(async move {
            let (raw_path, line, character) = parse_position_input(&input)?;
            let path = resolve_path(&workdir, &raw_path)?;
            let lsp_res = tokio::select! {
                () = canceller.cancelled() => return Err(ToolError::Cancelled),
                res = manager.references(&workdir, &path, line, character) => res,
            };
            if let Some(res) = lsp_res {
                Ok(finalize_lsp_json(res, max_output_bytes))
            } else {
                let wd = workdir.clone();
                let p = path.clone();
                let fallback = tokio::select! {
                    () = canceller.cancelled() => return Err(ToolError::Cancelled),
                    res = tokio::task::spawn_blocking(move || {
                        let ident = crate::symbol_index::identifier_at_position(&p, line, character)?;
                        let refs = crate::symbol_index::find_references(&wd, &ident, 30);
                        (!refs.is_empty()).then(|| {
                            json!({
                                "source": "builtin_symbol_index_fallback",
                                "symbol": ident,
                                "references": refs,
                            })
                        })
                    }) => res.ok().flatten(),
                };
                match fallback {
                    Some(res) => Ok(finalize_lsp_json(res, max_output_bytes)),
                    None => Ok(ToolResult::ok_text(format!(
                        "LSP references unavailable for {raw_path}:{line}:{character} (also checked builtin symbol index)"
                    ))),
                }
            }
        })
    }
}

/// `lsp.symbols`：列出源码文件的 LSP 符号大纲。
pub struct LspSymbolsTool {
    manager: Arc<LspClientManager>,
    schema: ToolSchema,
}

impl LspSymbolsTool {
    /// 构造 `lsp.symbols` 工具。
    #[must_use]
    pub fn new(manager: Arc<LspClientManager>) -> Self {
        Self {
            manager,
            schema: ToolSchema {
                name: "lsp.symbols".into(),
                description: "列出源码文件的 LSP 符号大纲（函数/结构体/接口/方法）。".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "工作区内源码文件路径" }
                    },
                    "required": ["path"]
                }),
            },
        }
    }
}

impl Tool for LspSymbolsTool {
    fn name(&self) -> &'static str {
        "lsp.symbols"
    }
    fn schema(&self) -> &ToolSchema {
        &self.schema
    }
    fn side_effect(&self) -> SideEffect {
        SideEffect::None
    }
    fn execute(
        &self,
        input: Value,
        ctx: &ToolContext,
    ) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
        let manager = Arc::clone(&self.manager);
        let workdir = ctx.workdir.clone();
        let max_output_bytes = ctx.max_output_bytes;
        let canceller = ctx.canceller.clone();
        Box::pin(async move {
            let raw_path = input
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| ToolError::InvalidInput("missing required field `path`".into()))?;
            let path = resolve_path(&workdir, raw_path)?;
            let lsp_res = tokio::select! {
                () = canceller.cancelled() => return Err(ToolError::Cancelled),
                res = manager.document_symbols(&workdir, &path) => res,
            };
            if let Some(res) = lsp_res {
                Ok(finalize_lsp_json(res, max_output_bytes))
            } else {
                let p = path.clone();
                let rel = raw_path.replace('\\', "/");
                let fallback = tokio::select! {
                    () = canceller.cancelled() => return Err(ToolError::Cancelled),
                    res = tokio::task::spawn_blocking(move || {
                        let meta = std::fs::symlink_metadata(p.as_std_path()).ok()?;
                        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > 512 * 1024 {
                            return None;
                        }
                        let raw = minicoding_core::util::read_file_strict_bounded_utf8(
                            p.as_std_path(),
                            512 * 1024,
                        )
                        .ok()?;
                        let sensitive = crate::fs::is_sensitive_path(camino::Utf8Path::new(&rel))
                            || crate::fs::is_sensitive_path(&p);
                        let content = if sensitive {
                            minicoding_core::policy::redact(&raw)
                        } else {
                            raw
                        };
                        let syms = crate::symbol_index::extract_file_symbols(&rel, &content);
                        (!syms.is_empty()).then(|| {
                            json!({
                                "source": "builtin_symbol_index_fallback",
                                "path": rel,
                                "symbols": syms,
                            })
                        })
                    }) => res.ok().flatten(),
                };
                match fallback {
                    Some(res) => Ok(finalize_lsp_json(res, max_output_bytes)),
                    None => Ok(ToolResult::ok_text(format!(
                        "LSP symbols unavailable for {raw_path}"
                    ))),
                }
            }
        })
    }
}

/// 递归对 LSP JSON 载荷内的字符串执行 C-04 脱敏，并按 `max_output_bytes` 做 C-07 有界保护。
fn finalize_lsp_json(mut value: Value, max_output_bytes: usize) -> ToolResult {
    fn redact_json_strings(v: &mut Value) {
        match v {
            Value::String(s) => *s = minicoding_core::policy::redact(s),
            Value::Array(items) => {
                for item in items {
                    redact_json_strings(item);
                }
            }
            Value::Object(map) => {
                for val in map.values_mut() {
                    redact_json_strings(val);
                }
            }
            _ => {}
        }
    }
    redact_json_strings(&mut value);
    let serialized = value.to_string();
    if serialized.len() > max_output_bytes {
        let (text, truncated) = crate::util::truncate_output(serialized, max_output_bytes);
        let bytes = text.len();
        let mut res = ToolResult::ok_text(text);
        res.metadata.truncated = truncated;
        res.metadata.bytes = bytes;
        return res;
    }
    let bytes = serialized.len();
    let mut res = ToolResult::ok_json(value);
    res.metadata.bytes = bytes;
    res
}

fn position_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": { "type": "string", "description": "工作区内源码文件路径" },
            "line": { "type": "integer", "minimum": 1, "description": "1-based 行号" },
            "character": { "type": "integer", "minimum": 1, "description": "1-based 列号" }
        },
        "required": ["path", "line", "character"]
    })
}

fn parse_position_input(input: &Value) -> Result<(String, u32, u32), ToolError> {
    let path = input
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError::InvalidInput("missing required field `path`".into()))?
        .to_string();
    let line = input
        .get("line")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&v| v >= 1)
        .ok_or_else(|| ToolError::InvalidInput("missing or invalid 1-based `line`".into()))?;
    let character = input
        .get("character")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .filter(|&v| v >= 1)
        .ok_or_else(|| ToolError::InvalidInput("missing or invalid 1-based `character`".into()))?;
    Ok((path, line, character))
}

/// 将 Agent 侧 LSP 只读工具组注册进 `ToolRegistry`。
pub fn register_lsp_tools(registry: &mut ToolRegistry, manager: Arc<LspClientManager>) {
    registry.register(Arc::new(LspDiagnosticsTool::new(Arc::clone(&manager))));
    registry.register(Arc::new(LspDefinitionTool::new(Arc::clone(&manager))));
    registry.register(Arc::new(LspReferencesTool::new(Arc::clone(&manager))));
    registry.register(Arc::new(LspSymbolsTool::new(manager)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use minicoding_core::model::ToolContent;

    #[test]
    fn finalize_lsp_json_redacts_secrets_and_caps_oversized_payloads() {
        let secret = "sk-1234567890abcdef1234567890abcdef";
        let small = finalize_lsp_json(
            json!({ "symbol": "cfg", "note": format!("token={secret}") }),
            4096,
        );
        assert!(!small.metadata.truncated);
        let ToolContent::Json(v) = small.content else {
            panic!("expected json");
        };
        assert!(!v.to_string().contains(secret));

        let big = finalize_lsp_json(json!({ "data": "x".repeat(500) }), 120);
        assert!(big.metadata.truncated);
        let ToolContent::Text(t) = big.content else {
            panic!("oversized json must degrade to truncated text");
        };
        assert!(t.len() <= 120);
    }
}
