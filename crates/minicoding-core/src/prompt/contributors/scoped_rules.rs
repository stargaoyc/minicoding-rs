//! 路径作用域规则加载器（`ScopedRulesContributor`，顺序 `Extension`，`cacheable = false`）。
//!
//! 借鉴 2026 Claude Code (`.claude/rules/` `paths:`) 与 Cursor (`.cursor/rules/` `globs:`) 最佳实践：
//! - 从 `<workdir>/.minicoding/rules/*.md`（及嵌套子目录，最多 32 个非符号链接文件）读取声明式规则；
//! - 支持 YAML Frontmatter 的 `paths:` 或 `globs:` 列表/数组/单串通配符（支持 `**`、`*`、`?` 与 `{a,b}`）；
//!   - **无 `paths`/`globs`**：视为无条件生效的专题规则（始终注入）；
//!   - **带 `paths`/`globs`**：仅当当前会话 `ctx.active_files`（已读/改/提及的工作区文件）至少命中一个
//!     glob 时才按需注入，避免后端规则污染前端会话，显著节省 token 并提升遵循度；
//! - 位于易变尾段（`Extension`，`cacheable = false`），动态激活绝不击穿前置 Prompt Cache；
//! - 安全约束：拒绝符号链接目录/文件（C-03）、单文件 ≤ 16 KiB、总注入 ≤ 24 KiB（C-07）并经 C-04 脱敏。

use crate::model::PromptError;
use crate::prompt::{PromptContext, PromptContributor, PromptSection, PromptSectionOrder};
use crate::provider::BoxFuture;
use camino::Utf8Path;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use std::time::UNIX_EPOCH;

/// 路径作用域规则相对工作区的目录（按优先级依次扫描，兼容 2026 `.agents/rules` 开放约定）。
pub const RULES_REL_DIR: &str = ".minicoding/rules";
const RULE_REL_DIRS: &[&str] = &[RULES_REL_DIR, ".agents/rules"];

const MAX_RULE_FILES: usize = 32;
const MAX_SINGLE_RULE_BYTES: usize = 16 * 1024;
const MAX_TOTAL_INJECTED_BYTES: usize = 24 * 1024;
const MAX_DIR_DEPTH: usize = 4;
const MAX_CACHED_RULE_DIRS: usize = 8;
const MAX_BRACE_EXPANSIONS: usize = 32;

fn sanitize_inline_meta(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

#[derive(Debug, Clone)]
struct CachedRuleEntry {
    mtime_ns: u128,
    len: u64,
    parsed: ParsedRuleFile,
}

static RULES_CACHE: LazyLock<Mutex<HashMap<PathBuf, BTreeMap<String, CachedRuleEntry>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// 路径作用域规则 contributor。
#[derive(Debug, Default, Clone, Copy)]
pub struct ScopedRulesContributor;

impl PromptContributor for ScopedRulesContributor {
    fn name(&self) -> &'static str {
        "scoped_rules"
    }

    fn order(&self) -> PromptSectionOrder {
        PromptSectionOrder::Extension
    }

    fn cacheable(&self) -> bool {
        false
    }

    fn build(&self, ctx: &PromptContext) -> BoxFuture<'_, Result<PromptSection, PromptError>> {
        let workdir = ctx.workdir.clone();
        let active_files = ctx.active_files.clone();
        Box::pin(async move {
            let rendered = tokio::task::spawn_blocking(move || {
                load_matching_scoped_rules(&workdir, &active_files)
            })
            .await
            .unwrap_or(None);
            let Some(body) = rendered else {
                return Ok(PromptSection::empty(
                    "scoped_rules",
                    PromptSectionOrder::Extension,
                ));
            };
            Ok(PromptSection::with_boundary(
                "scoped_rules",
                body,
                PromptSectionOrder::Extension,
                false,
                "scoped_rules",
            ))
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedRuleFile {
    rel_name: String,
    priority: u8,
    description: Option<String>,
    globs: Vec<String>,
    body: String,
}

fn evict_rules_cache_dir(dir_path: &std::path::Path) {
    let mut cache = RULES_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.remove(dir_path);
    if let Ok(canon) = dir_path.canonicalize() {
        cache.remove(&canon);
    }
}

/// 扫描 `<workdir>/.minicoding/rules/` 与 `<workdir>/.agents/rules/`，按 `active_files` 过滤并按优先级置顶排序。
fn load_matching_scoped_rules(workdir: &Utf8Path, active_files: &[String]) -> Option<String> {
    let mut parsed_rules: Vec<ParsedRuleFile> = Vec::new();
    for rel_dir in RULE_REL_DIRS {
        let rules_dir = workdir.join(rel_dir);
        let dir_path = rules_dir.as_std_path();
        let Ok(meta) = std::fs::symlink_metadata(dir_path) else {
            evict_rules_cache_dir(dir_path);
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            evict_rules_cache_dir(dir_path);
            continue;
        }
        if let Some(parent) = dir_path.parent()
            && let Ok(pmeta) = std::fs::symlink_metadata(parent)
            && pmeta.file_type().is_symlink()
        {
            evict_rules_cache_dir(dir_path);
            continue;
        }
        let mut files: BTreeMap<String, std::path::PathBuf> = BTreeMap::new();
        collect_rule_md_files(dir_path, dir_path, 0, &mut files);
        if files.is_empty() {
            evict_rules_cache_dir(dir_path);
        } else {
            parsed_rules.extend(load_parsed_rules_cached(dir_path, &files));
        }
    }
    if parsed_rules.is_empty() {
        return None;
    }

    let norm_active: Vec<String> = active_files
        .iter()
        .map(|p| normalize_rel_path(p))
        .filter(|p| !p.is_empty())
        .collect();

    let mut matched_rules: Vec<ParsedRuleFile> = Vec::new();
    for parsed in parsed_rules {
        if parsed.body.trim().is_empty() {
            continue;
        }
        let applies = parsed.globs.is_empty()
            || parsed.globs.iter().any(|pattern| {
                norm_active
                    .iter()
                    .any(|file| glob_matches(pattern, file.as_str()))
            });
        if applies {
            matched_rules.push(parsed);
        }
    }

    if matched_rules.is_empty() {
        return None;
    }
    // 显式优先级（critical/high=0 < normal=1 < low=2）置顶排序，同级按路径字典序确定性排列。
    matched_rules.sort_by(|a, b| {
        a.priority
            .cmp(&b.priority)
            .then_with(|| a.rel_name.cmp(&b.rel_name))
    });

    let mut out = String::new();
    for rule in matched_rules {
        let mut section = String::new();
        let safe_name = sanitize_inline_meta(&rule.rel_name);
        let scope_label = if rule.globs.is_empty() {
            "always".to_string()
        } else {
            sanitize_inline_meta(&rule.globs.join(", "))
        };
        let _ = writeln!(section, "## Rule: {safe_name} (scope: {scope_label})");
        if let Some(desc) = &rule.description {
            let safe_desc = sanitize_inline_meta(desc);
            let _ = writeln!(section, "_{safe_desc}_");
        }
        section.push_str(rule.body.trim());
        section.push_str("\n\n");
        let redacted = crate::policy::redact(&section);
        if out.len().saturating_add(redacted.len()) > MAX_TOTAL_INJECTED_BYTES {
            if !out.is_empty() {
                break;
            }
            let mut end = MAX_TOTAL_INJECTED_BYTES.min(redacted.len());
            while end > 0 && !redacted.is_char_boundary(end) {
                end -= 1;
            }
            out.push_str(&redacted[..end]);
            break;
        }
        out.push_str(&redacted);
    }
    let trimmed = out.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// 按 `(path, mtime_ns, len)` 增量缓存解析后的规则文件（盘读与 YAML 解析在全局锁外执行，避免并发会话阻塞）。
fn load_parsed_rules_cached(
    dir_path: &std::path::Path,
    files: &BTreeMap<String, PathBuf>,
) -> Vec<ParsedRuleFile> {
    let key = dir_path
        .canonicalize()
        .unwrap_or_else(|_| dir_path.to_path_buf());

    // 1. 锁外 stat：过滤符号链接并采集当前 `(mtime_ns, len)`
    let mut stat_list: Vec<(String, PathBuf, u128, u64)> = Vec::with_capacity(files.len());
    for (rel_name, abs_path) in files {
        let Ok(meta) = std::fs::symlink_metadata(abs_path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        stat_list.push((rel_name.clone(), abs_path.clone(), mtime_ns, meta.len()));
    }

    // 2. 短锁查表：直接复用命中项，仅收集需要重读解析的变更文件
    let mut result: Vec<ParsedRuleFile> = Vec::with_capacity(stat_list.len());
    let mut to_parse: Vec<(String, PathBuf, u128, u64)> = Vec::new();
    {
        let mut cache = RULES_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !cache.contains_key(&key)
            && cache.len() >= MAX_CACHED_RULE_DIRS
            && let Some(evict) = cache.keys().next().cloned()
        {
            cache.remove(&evict);
        }
        let dir_cache = cache.entry(key.clone()).or_default();
        dir_cache.retain(|rel, _| files.contains_key(rel));

        for (rel_name, abs_path, mtime_ns, len) in stat_list {
            if let Some(hit) = dir_cache.get(&rel_name)
                && hit.mtime_ns == mtime_ns
                && hit.len == len
            {
                result.push(hit.parsed.clone());
            } else {
                to_parse.push((rel_name, abs_path, mtime_ns, len));
            }
        }
    }

    // 3. 锁外读取与解析未命中/变更文件
    if to_parse.is_empty() {
        return result;
    }
    let mut freshly_parsed: Vec<(String, CachedRuleEntry)> = Vec::with_capacity(to_parse.len());
    for (rel_name, abs_path, mtime_ns, len) in to_parse {
        let Ok(raw_text) = crate::util::read_file_bounded_utf8(&abs_path, MAX_SINGLE_RULE_BYTES)
        else {
            continue;
        };
        let parsed = parse_rule_markdown(&rel_name, &raw_text);
        result.push(parsed.clone());
        freshly_parsed.push((
            rel_name,
            CachedRuleEntry {
                mtime_ns,
                len,
                parsed,
            },
        ));
    }

    // 4. 短锁回写增量解析条目
    if !freshly_parsed.is_empty() {
        let mut cache = RULES_CACHE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir_cache = cache.entry(key).or_default();
        for (rel_name, entry) in freshly_parsed {
            dir_cache.insert(rel_name, entry);
        }
    }
    result
}

fn collect_rule_md_files(
    root: &std::path::Path,
    dir: &std::path::Path,
    depth: usize,
    out: &mut BTreeMap<String, std::path::PathBuf>,
) {
    if depth > MAX_DIR_DEPTH || out.len() >= MAX_RULE_FILES {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    // 先按路径字典序稳定排序再遍历，确保规则数超过 `MAX_RULE_FILES` 时截断子集跨平台确定。
    let mut paths: Vec<std::path::PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if out.len() >= MAX_RULE_FILES {
            break;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            collect_rule_md_files(root, &path, depth + 1, out);
        } else if meta.is_file()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
        {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            out.insert(rel, path);
        }
    }
}

fn normalize_rel_path(raw: &str) -> String {
    raw.trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_string()
}

/// 解析规则 Markdown 的可选 YAML Frontmatter（支持 `paths:` 与 `globs:` 双字段兼容）。
fn parse_rule_markdown(rel_name: &str, raw: &str) -> ParsedRuleFile {
    let normalized = raw.replace("\r\n", "\n");
    let trimmed = normalized.trim_start_matches('\u{FEFF}');
    let Some(rest) = trimmed.strip_prefix("---\n") else {
        return ParsedRuleFile {
            rel_name: rel_name.to_string(),
            priority: 1,
            description: None,
            globs: Vec::new(),
            body: trimmed.to_string(),
        };
    };
    let Some(end_idx) = rest.find("\n---") else {
        return ParsedRuleFile {
            rel_name: rel_name.to_string(),
            priority: 1,
            description: None,
            globs: Vec::new(),
            body: trimmed.to_string(),
        };
    };
    let fm = &rest[..end_idx];
    let after_marker = &rest[end_idx + 4..];
    let body = after_marker
        .strip_prefix('\n')
        .unwrap_or(after_marker)
        .to_string();

    let mut priority: u8 = 1;
    let mut description: Option<String> = None;
    let mut globs: Vec<String> = Vec::new();
    let mut in_glob_list = false;

    for line in fm.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if let Some(item) = t.strip_prefix("- ") {
            if in_glob_list {
                let cleaned = unquote_yaml(item);
                if !cleaned.is_empty() {
                    globs.push(cleaned);
                }
            }
            continue;
        }
        in_glob_list = false;
        let Some((key_raw, val_raw)) = t.split_once(':') else {
            continue;
        };
        let key = key_raw.trim().to_ascii_lowercase();
        let val = val_raw.trim();
        match key.as_str() {
            "paths" | "globs" => {
                if val.is_empty() {
                    in_glob_list = true;
                } else if let Some(inner) = val.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
                {
                    for part in inner.split(',') {
                        let cleaned = unquote_yaml(part);
                        if !cleaned.is_empty() {
                            globs.push(cleaned);
                        }
                    }
                } else {
                    let cleaned = unquote_yaml(val);
                    if !cleaned.is_empty() {
                        globs.push(cleaned);
                    }
                }
            }
            "priority" => {
                priority = match unquote_yaml(val).to_ascii_lowercase().as_str() {
                    "critical" | "high" | "0" => 0,
                    "low" | "2" => 2,
                    _ => 1,
                };
            }
            "description" => {
                let cleaned = unquote_yaml(val);
                if !cleaned.is_empty() {
                    description = Some(cleaned);
                }
            }
            _ => {}
        }
    }

    ParsedRuleFile {
        rel_name: rel_name.to_string(),
        priority,
        description,
        globs,
        body,
    }
}

fn unquote_yaml(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')))
    {
        t[1..t.len() - 1].trim().to_string()
    } else {
        t.to_string()
    }
}

/// 纯 Rust 路径 glob 匹配器（支持 `**` 跨目录、`*` 单段、`?` 单字符与 `{a,b}` 花括号展开）。
#[must_use]
pub fn glob_matches(pattern: &str, path: &str) -> bool {
    let norm_pat = normalize_rel_path(pattern);
    let norm_path = normalize_rel_path(path);
    if norm_pat.is_empty() || norm_path.is_empty() {
        return false;
    }
    for expanded in expand_braces(&norm_pat) {
        let p_segs: Vec<&str> = expanded.split('/').filter(|s| !s.is_empty()).collect();
        let t_segs: Vec<&str> = norm_path.split('/').filter(|s| !s.is_empty()).collect();
        if match_segments(&p_segs, &t_segs) {
            return true;
        }
    }
    false
}

fn expand_braces(pattern: &str) -> Vec<String> {
    let mut current = vec![pattern.to_string()];
    for _ in 0..8 {
        let mut next = Vec::new();
        let mut changed = false;
        for pat in current {
            if let Some(open) = pat.find('{')
                && let Some(rel_close) = pat[open + 1..].find('}')
            {
                changed = true;
                let close = open + 1 + rel_close;
                let prefix = &pat[..open];
                let suffix = &pat[close + 1..];
                for alt in pat[open + 1..close].split(',') {
                    if next.len() >= MAX_BRACE_EXPANSIONS {
                        break;
                    }
                    next.push(format!("{prefix}{}{suffix}", alt.trim()));
                }
            } else if next.len() < MAX_BRACE_EXPANSIONS {
                next.push(pat);
            }
            if next.len() >= MAX_BRACE_EXPANSIONS {
                break;
            }
        }
        current = next;
        if !changed {
            break;
        }
    }
    current
}

fn match_segments(pat: &[&str], target: &[&str]) -> bool {
    let (m, n) = (pat.len(), target.len());
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[0][0] = true;
    for i in 1..=m {
        if pat[i - 1] == "**" {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=m {
        for j in 1..=n {
            if pat[i - 1] == "**" {
                dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
            } else if match_single_segment(pat[i - 1], target[j - 1]) {
                dp[i][j] = dp[i - 1][j - 1];
            }
        }
    }
    dp[m][n]
}

fn match_single_segment(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (m, n) = (p.len(), t.len());
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[0][0] = true;
    for i in 1..=m {
        if p[i - 1] == '*' {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=m {
        for j in 1..=n {
            if p[i - 1] == '*' {
                dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
            } else if p[i - 1] == '?' || p[i - 1] == t[j - 1] {
                dp[i][j] = dp[i - 1][j - 1];
            }
        }
    }
    dp[m][n]
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use crate::model::SessionId;
    use camino::Utf8PathBuf;

    #[test]
    fn glob_matches_supports_doublestar_braces_and_nested_paths() {
        assert!(glob_matches("**/*.rs", "src/main.rs"));
        assert!(glob_matches("**/*.rs", "crates/core/src/lib.rs"));
        assert!(glob_matches(
            "crates/minicoding-web/**/*.{ts,tsx}",
            "crates/minicoding-web/src/App.tsx"
        ));
        assert!(!glob_matches(
            "crates/minicoding-web/**/*.{ts,tsx}",
            "crates/minicoding-core/src/lib.rs"
        ));
        assert!(glob_matches("src/api/*.js", "src/api/routes.js"));
        assert!(!glob_matches("src/api/*.js", "src/api/v2/routes.js"));
        // 多组花括号迭代展开（受 MAX_BRACE_EXPANSIONS 上限约束防指数放大）
        assert!(glob_matches(
            "{crates,apps}/**/*.{ts,tsx}",
            "apps/web/src/App.tsx"
        ));
        assert!(glob_matches(
            "{crates,apps}/**/*.{ts,tsx}",
            "crates/ui/index.ts"
        ));
        assert!(!glob_matches(
            "{crates,apps}/**/*.{ts,tsx}",
            "docs/guide/index.ts"
        ));
        assert!(expand_braces("{a,b,c,d}{1,2,3,4}{x,y,z,w}").len() <= MAX_BRACE_EXPANSIONS);
    }

    #[tokio::test]
    async fn scoped_rules_only_inject_matching_globs_plus_unconditional_rules() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let workdir = Utf8PathBuf::from_path_buf(tmp.path().to_path_buf()).expect("utf8");
        let rules_dir = workdir.join(".minicoding/rules");
        std::fs::create_dir_all(rules_dir.as_std_path()).expect("mkdir rules");

        std::fs::write(
            rules_dir.join("01-rust.md"),
            "---\npaths:\n  - \"crates/**/*.rs\"\ndescription: Rust crate rules\n---\nNever use unwrap in prod.\n",
        )
        .expect("write rust rule");
        std::fs::write(
            rules_dir.join("02-web.md"),
            "---\nglobs: [\"web/**/*.tsx\"]\n---\nUse Tailwind tokens only.\n",
        )
        .expect("write web rule");
        std::fs::write(
            rules_dir.join("03-global.md"),
            "Always write regression tests.\n",
        )
        .expect("write global rule");

        let contrib = ScopedRulesContributor;
        let ctx_rust = PromptContext::new(SessionId::new(), workdir.clone())
            .with_active_files(vec!["crates/minicoding-core/src/lib.rs".into()]);
        let sec = contrib.build(&ctx_rust).await.expect("build");
        assert!(!sec.is_empty());
        assert_eq!(sec.boundary, Some("scoped_rules"));
        assert!(sec.content.contains("Never use unwrap in prod."));
        assert!(sec.content.contains("Always write regression tests."));
        assert!(!sec.content.contains("Use Tailwind tokens only."));

        let ctx_web = PromptContext::new(SessionId::new(), workdir)
            .with_active_files(vec!["web/src/App.tsx".into()]);
        let sec_web = contrib.build(&ctx_web).await.expect("build web");
        assert!(sec_web.content.contains("Use Tailwind tokens only."));
        assert!(!sec_web.content.contains("Never use unwrap in prod."));
    }
}
