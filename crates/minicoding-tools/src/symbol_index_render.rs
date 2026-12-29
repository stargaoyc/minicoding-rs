//! `repo.map` 符号查询输出渲染与代码上下文片段提取辅助（自 `symbol_index.rs` 拆分）。

use super::{
    MAX_INDEX_FILE_BYTES, ensure_workspace_indexed, extract_file_symbols,
    find_definitions_in_indexed, find_references, search_symbols, search_symbols_in_indexed,
};
use camino::Utf8Path;
use minicoding_core::model::ToolError;
use std::fmt::Write as _;

/// 零堆分配 ASCII 忽略大小写子串包含检测（用于 `search_symbols` 锁内高速筛选）。
pub(super) fn contains_ignore_ascii_case(haystack: &str, needle_lower: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = needle_lower.as_bytes();
    if nb.is_empty() {
        return true;
    }
    if hb.len() < nb.len() {
        return false;
    }
    hb.windows(nb.len()).any(|w| w.eq_ignore_ascii_case(nb))
}

/// 零堆分配判断 `scope::name` 是否匹配 `needle_lower`（避免锁内 `format!` 与 `to_ascii_lowercase` 堆分配）。
pub(super) fn scoped_matches_lower(scope: &str, name: &str, needle_lower: &str) -> (bool, bool) {
    let exact = scope.len() + 2 + name.len() == needle_lower.len()
        && needle_lower.as_bytes().get(scope.len()..scope.len() + 2) == Some(b"::")
        && scope
            .as_bytes()
            .eq_ignore_ascii_case(&needle_lower.as_bytes()[..scope.len()])
        && name
            .as_bytes()
            .eq_ignore_ascii_case(&needle_lower.as_bytes()[scope.len() + 2..]);
    if exact {
        return (true, true);
    }
    if contains_ignore_ascii_case(scope, needle_lower)
        || contains_ignore_ascii_case(name, needle_lower)
    {
        return (false, true);
    }
    if needle_lower.contains(':')
        && let Some((left, right)) = needle_lower.split_once("::")
    {
        let left_ok = left.is_empty()
            || (scope.len() >= left.len()
                && scope.as_bytes()[scope.len() - left.len()..]
                    .eq_ignore_ascii_case(left.as_bytes()));
        let right_ok = right.is_empty()
            || (name.len() >= right.len()
                && name.as_bytes()[..right.len()].eq_ignore_ascii_case(right.as_bytes()));
        return (false, left_ok && right_ok);
    }
    (false, false)
}

pub(super) fn brace_delta(line: &str) -> i32 {
    let mut delta = 0i32;
    for ch in line.chars() {
        if ch == '{' {
            delta += 1;
        } else if ch == '}' {
            delta -= 1;
        }
    }
    delta
}

pub(super) fn clip_line(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let prefix: String = s.chars().take(max_chars).collect();
    format!("{prefix}…")
}

/// 读取定义点周围的紧凑代码上下文（定义行及其后 4 行），带体积上限与 C-04 敏感脱敏。
pub(super) fn read_definition_snippet(
    workdir: &Utf8Path,
    rel_path: &str,
    line: u32,
) -> Option<String> {
    let abs = workdir.join(rel_path);
    let meta = std::fs::symlink_metadata(abs.as_std_path()).ok()?;
    if meta.file_type().is_symlink() || !meta.is_file() || meta.len() > MAX_INDEX_FILE_BYTES {
        return None;
    }
    let raw = minicoding_core::util::read_file_strict_bounded_utf8(
        abs.as_std_path(),
        usize::try_from(MAX_INDEX_FILE_BYTES).unwrap_or(512 * 1024),
    )
    .ok()?;
    let sensitive =
        crate::fs::is_sensitive_path(Utf8Path::new(rel_path)) || crate::fs::is_sensitive_path(&abs);
    let text = if sensitive {
        minicoding_core::policy::redact(&raw)
    } else {
        raw
    };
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
    let meta = std::fs::symlink_metadata(resolved.as_std_path())?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(ToolError::InvalidInput(format!(
            "refusing symlink or non-regular file `{rel}` for outline (C-03)"
        )));
    }
    if meta.len() > MAX_INDEX_FILE_BYTES {
        return Err(ToolError::InvalidInput(format!(
            "file `{rel}` exceeds {} KiB outline limit (C-07)",
            MAX_INDEX_FILE_BYTES / 1024
        )));
    }
    let raw = minicoding_core::util::read_file_strict_bounded_utf8(
        resolved.as_std_path(),
        usize::try_from(MAX_INDEX_FILE_BYTES).unwrap_or(512 * 1024),
    )?;
    let sensitive =
        crate::fs::is_sensitive_path(Utf8Path::new(rel)) || crate::fs::is_sensitive_path(resolved);
    let content = if sensitive {
        minicoding_core::policy::redact(&raw)
    } else {
        raw
    };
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
            let key = ensure_workspace_indexed(workdir);
            let defs = find_definitions_in_indexed(&key, query, limit);
            if defs.is_empty() {
                let fuzzy = search_symbols_in_indexed(&key, query, 5);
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
            "unsupported repo.map action `{other}` (expected map|search|definition|references|outline)"
        ))),
    }
}
