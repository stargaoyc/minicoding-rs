//! `repo.symbol` 输出渲染与代码上下文片段提取辅助（自 `symbol_index.rs` 拆分）。

use super::{
    MAX_INDEX_FILE_BYTES, extract_file_symbols, find_definitions, find_references, search_symbols,
};
use camino::Utf8Path;
use minicoding_core::model::ToolError;
use std::fmt::Write as _;

/// 读取定义点周围的紧凑代码上下文（定义行及其后 4 行），助力模型一步完成符号跳转。
pub(super) fn read_definition_snippet(
    workdir: &Utf8Path,
    rel_path: &str,
    line: u32,
) -> Option<String> {
    let abs = workdir.join(rel_path);
    let text = std::fs::read_to_string(abs.as_std_path()).ok()?;
    let start = line.saturating_sub(1) as usize;
    let lines: Vec<&str> = text.lines().skip(start).take(5).collect();
    if lines.is_empty() {
        return None;
    }
    let mut out = String::new();
    for (i, l) in lines.iter().enumerate() {
        let _ = writeln!(out, "  {:>4} | {l}", start + i + 1);
    }
    Some(out)
}

pub(super) fn render_outline(
    resolved: &Utf8Path,
    rel: &str,
    limit: usize,
) -> Result<String, ToolError> {
    let meta = std::fs::metadata(resolved.as_std_path())?;
    if meta.len() > MAX_INDEX_FILE_BYTES {
        return Err(ToolError::InvalidInput(format!(
            "file `{rel}` exceeds {} KiB outline limit (C-07)",
            MAX_INDEX_FILE_BYTES / 1024
        )));
    }
    let content = std::fs::read_to_string(resolved.as_std_path())?;
    let syms = extract_file_symbols(rel, &content);
    if syms.is_empty() {
        return Ok(format!("(no symbols extracted from {rel})"));
    }
    let mut out = format!("# Outline: {rel} ({} symbols)\n", syms.len());
    for s in syms.into_iter().take(limit) {
        let scope_prefix = s
            .scope
            .as_deref()
            .map_or_else(String::new, |sc| format!("{sc}::"));
        let _ = writeln!(
            out,
            "  L{}:{}  [{}] {}{} — {}",
            s.line, s.column, s.kind, scope_prefix, s.name, s.signature
        );
    }
    Ok(out)
}

pub(super) fn render_symbol_query(
    workdir: &Utf8Path,
    action: &str,
    query: &str,
    limit: usize,
) -> Result<String, ToolError> {
    match action {
        "search" => {
            let hits = search_symbols(workdir, query, limit);
            if hits.is_empty() {
                return Ok(format!("(no symbols matching `{query}`)"));
            }
            let mut out = format!("# Symbol Search `{query}` ({} matches)\n", hits.len());
            for s in hits {
                let scope_prefix = s
                    .scope
                    .as_deref()
                    .map_or_else(String::new, |sc| format!("{sc}::"));
                let _ = writeln!(
                    out,
                    "{}:{}:{}  [{}] {}{}\n    {}",
                    s.path, s.line, s.column, s.kind, scope_prefix, s.name, s.signature
                );
            }
            Ok(out)
        }
        "definition" => {
            let defs = find_definitions(workdir, query, limit);
            if defs.is_empty() {
                let fuzzy = search_symbols(workdir, query, 5);
                let mut msg = format!("no exact definition found for `{query}`.");
                if !fuzzy.is_empty() {
                    msg.push_str(" Closest symbols: ");
                    let names: Vec<String> = fuzzy
                        .into_iter()
                        .map(|s| format!("{} ({}:{})", s.name, s.path, s.line))
                        .collect();
                    msg.push_str(&names.join(", "));
                }
                return Ok(msg);
            }
            let mut out = format!("# Definitions for `{query}` ({} found)\n", defs.len());
            for d in defs {
                let scope_prefix = d
                    .scope
                    .as_deref()
                    .map_or_else(String::new, |sc| format!("{sc}::"));
                let _ = writeln!(
                    out,
                    "\n{}:{}:{}  [{}] {}{}",
                    d.path, d.line, d.column, d.kind, scope_prefix, d.name
                );
                if let Some(snippet) = read_definition_snippet(workdir, &d.path, d.line) {
                    out.push_str(&snippet);
                }
            }
            Ok(out)
        }
        "references" => {
            let refs = find_references(workdir, query, limit);
            if refs.is_empty() {
                return Ok(format!("(no cross-file references found for `{query}`)"));
            }
            let mut out = format!("# References for `{query}` ({} sites)\n", refs.len());
            for r in refs {
                let _ = writeln!(out, "{}:{}:{}  {}", r.path, r.line, r.column, r.preview);
            }
            Ok(out)
        }
        other => Err(ToolError::InvalidInput(format!(
            "unsupported repo.symbol action `{other}` (expected search|definition|references|outline)"
        ))),
    }
}
