//! 多语言源码符号提取器（Rust / TypeScript / JavaScript / Python / Go，自 `symbol_index.rs` 拆分）。

use super::SymbolEntry;
use super::render::{brace_delta, clip_line};
use regex::Regex;
use std::sync::LazyLock;

static RUST_IMPL_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^\s*impl(?:<[^>]*>)?\s+(?:[A-Za-z_][A-Za-z0-9_:<>]*\s+for\s+)?([A-Za-z_][A-Za-z0-9_]*)",
    )
    .unwrap_or_else(|_| unreachable!())
});
static RUST_SYM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:default\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?(fn|struct|enum|trait|type|const|static|mod|macro_rules!)\s+([A-Za-z_][A-Za-z0-9_]*)")
        .unwrap_or_else(|_| unreachable!())
});
static TS_SYM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:export\s+)?(?:default\s+)?(?:declare\s+)?(?:abstract\s+)?(?:async\s+)?(function|class|interface|type|enum|const|let)\s+([A-Za-z_$][A-Za-z0-9_$]*)")
        .unwrap_or_else(|_| unreachable!())
});
static TS_METHOD_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:public\s+|private\s+|protected\s+|static\s+|readonly\s+|async\s+)*([A-Za-z_$][A-Za-z0-9_$]*)\s*\([^;]*\)\s*(?::[^{;]+)?\{")
        .unwrap_or_else(|_| unreachable!())
});
static PY_SYM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(\s*)(?:async\s+)?(def|class)\s+([A-Za-z_][A-Za-z0-9_]*)")
        .unwrap_or_else(|_| unreachable!())
});
static GO_SYM_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(func)(?:\s*\(([^)]*)\))?\s+([A-Za-z_][A-Za-z0-9_]*)|^(type|const|var)\s+([A-Za-z_][A-Za-z0-9_]*)")
        .unwrap_or_else(|_| unreachable!())
});

/// 判断路径扩展名是否属于受支持的源码语言。
pub(super) fn is_supported_source_ext(path: &std::path::Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "rs" | "ts" | "tsx" | "js" | "jsx" | "mts" | "mjs" | "py" | "pyi" | "go"
    )
}

/// 提取单个源码文件的全部符号大纲（用于 `repo.symbol(action="outline")` 与 `lsp.symbols` 回退）。
#[must_use]
pub fn extract_file_symbols(rel_path: &str, content: &str) -> Vec<SymbolEntry> {
    let ext = std::path::Path::new(rel_path)
        .extension()
        .and_then(|e| e.to_str())
        .map_or_default(str::to_ascii_lowercase);
    match ext.as_str() {
        "rs" => extract_rust_symbols(rel_path, content),
        "ts" | "tsx" | "js" | "jsx" | "mts" | "mjs" => extract_ts_symbols(rel_path, content),
        "py" | "pyi" => extract_python_symbols(rel_path, content),
        "go" => extract_go_symbols(rel_path, content),
        _ => Vec::new(),
    }
}

fn extract_rust_symbols(rel_path: &str, content: &str) -> Vec<SymbolEntry> {
    let mut out = Vec::new();
    let mut current_impl: Option<String> = None;
    let mut impl_brace_depth: i32 = 0;

    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        let line_no = u32::try_from(idx + 1).unwrap_or(u32::MAX);

        if current_impl.is_none()
            && let Some(cap) = RUST_IMPL_RE.captures(line)
            && let Some(ty) = cap.get(1)
        {
            current_impl = Some(ty.as_str().to_string());
            impl_brace_depth = brace_delta(trimmed);
            continue;
        }

        if let Some(cap) = RUST_SYM_RE.captures(line)
            && let (Some(kind_m), Some(name_m)) = (cap.get(1), cap.get(2))
        {
            let kind = if kind_m.as_str() == "fn" && current_impl.is_some() {
                "method"
            } else {
                kind_m.as_str()
            };
            let col = u32::try_from(line[..name_m.start()].chars().count() + 1).unwrap_or(1);
            out.push(SymbolEntry {
                name: name_m.as_str().to_string(),
                kind: kind.to_string(),
                path: rel_path.to_string(),
                line: line_no,
                column: col,
                scope: if kind == "method" {
                    current_impl.clone()
                } else {
                    None
                },
                signature: clip_line(trimmed, 120),
            });
        }

        if current_impl.is_some() {
            impl_brace_depth += brace_delta(trimmed);
            if impl_brace_depth <= 0 {
                current_impl = None;
                impl_brace_depth = 0;
            }
        }
    }
    out
}

fn extract_ts_symbols(rel_path: &str, content: &str) -> Vec<SymbolEntry> {
    const RESERVED: &[&str] = &[
        "if", "for", "while", "switch", "catch", "return", "function",
    ];
    let mut out = Vec::new();
    let mut current_class: Option<String> = None;
    let mut class_brace_depth: i32 = 0;

    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        let line_no = u32::try_from(idx + 1).unwrap_or(u32::MAX);

        if let Some(cap) = TS_SYM_RE.captures(line)
            && let (Some(kind_m), Some(name_m)) = (cap.get(1), cap.get(2))
        {
            let kind = kind_m.as_str();
            let name = name_m.as_str();
            // 仅收录顶层或 export 的 const/let（避免把函数内局部变量当符号索引）
            let is_top_or_export =
                !line.starts_with(' ') && !line.starts_with('\t') || trimmed.starts_with("export ");
            if matches!(kind, "const" | "let") && !is_top_or_export {
                // skip local variable
            } else {
                let col = u32::try_from(line[..name_m.start()].chars().count() + 1).unwrap_or(1);
                out.push(SymbolEntry {
                    name: name.to_string(),
                    kind: kind.to_string(),
                    path: rel_path.to_string(),
                    line: line_no,
                    column: col,
                    scope: None,
                    signature: clip_line(trimmed, 120),
                });
                if kind == "class" {
                    current_class = Some(name.to_string());
                    class_brace_depth = brace_delta(trimmed);
                    continue;
                }
            }
        } else if current_class.is_some()
            && let Some(cap) = TS_METHOD_RE.captures(line)
            && let Some(name_m) = cap.get(1)
            && !RESERVED.contains(&name_m.as_str())
        {
            let col = u32::try_from(line[..name_m.start()].chars().count() + 1).unwrap_or(1);
            out.push(SymbolEntry {
                name: name_m.as_str().to_string(),
                kind: "method".to_string(),
                path: rel_path.to_string(),
                line: line_no,
                column: col,
                scope: current_class.clone(),
                signature: clip_line(trimmed, 120),
            });
        }

        if current_class.is_some() {
            class_brace_depth += brace_delta(trimmed);
            if class_brace_depth <= 0 {
                current_class = None;
                class_brace_depth = 0;
            }
        }
    }
    out
}

fn extract_python_symbols(rel_path: &str, content: &str) -> Vec<SymbolEntry> {
    let mut out = Vec::new();
    let mut current_class: Option<(usize, String)> = None;

    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let line_no = u32::try_from(idx + 1).unwrap_or(u32::MAX);
        if let Some(cap) = PY_SYM_RE.captures(line)
            && let (Some(indent_m), Some(kind_m), Some(name_m)) =
                (cap.get(1), cap.get(2), cap.get(3))
        {
            let indent = indent_m.as_str().len();
            if let Some((cls_indent, _)) = &current_class
                && indent <= *cls_indent
            {
                current_class = None;
            }
            let kind = kind_m.as_str();
            let name = name_m.as_str();
            let col = u32::try_from(line[..name_m.start()].chars().count() + 1).unwrap_or(1);
            let scope = if kind == "def" {
                current_class.as_ref().map(|(_, c)| c.clone())
            } else {
                None
            };
            out.push(SymbolEntry {
                name: name.to_string(),
                kind: if scope.is_some() {
                    "method".to_string()
                } else {
                    kind.to_string()
                },
                path: rel_path.to_string(),
                line: line_no,
                column: col,
                scope,
                signature: clip_line(trimmed, 120),
            });
            if kind == "class" {
                current_class = Some((indent, name.to_string()));
            }
        }
    }
    out
}

fn extract_go_symbols(rel_path: &str, content: &str) -> Vec<SymbolEntry> {
    let mut out = Vec::new();
    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        let line_no = u32::try_from(idx + 1).unwrap_or(u32::MAX);
        if let Some(cap) = GO_SYM_RE.captures(line) {
            if let Some(name_m) = cap.get(3) {
                let recv = cap.get(2).map(|m| m.as_str().trim());
                let scope = recv.and_then(|r| {
                    r.split_whitespace()
                        .last()
                        .map(|t| t.trim_start_matches('*').to_string())
                });
                let col = u32::try_from(line[..name_m.start()].chars().count() + 1).unwrap_or(1);
                out.push(SymbolEntry {
                    name: name_m.as_str().to_string(),
                    kind: if scope.is_some() { "method" } else { "func" }.to_string(),
                    path: rel_path.to_string(),
                    line: line_no,
                    column: col,
                    scope,
                    signature: clip_line(trimmed, 120),
                });
            } else if let (Some(kind_m), Some(name_m)) = (cap.get(4), cap.get(5)) {
                let col = u32::try_from(line[..name_m.start()].chars().count() + 1).unwrap_or(1);
                out.push(SymbolEntry {
                    name: name_m.as_str().to_string(),
                    kind: kind_m.as_str().to_string(),
                    path: rel_path.to_string(),
                    line: line_no,
                    column: col,
                    scope: None,
                    signature: clip_line(trimmed, 120),
                });
            }
        }
    }
    out
}
