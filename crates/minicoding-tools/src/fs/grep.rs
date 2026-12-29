//! `fs.grep`：正则搜索文件内容。

use crate::util::{ensure_dir, resolve_path, truncate_output};
use camino::Utf8PathBuf;
use minicoding_core::model::{SideEffect, ToolError, ToolResult, ToolSchema};
use minicoding_core::provider::BoxFuture;
use minicoding_core::tool::{ListItem, ListKind, RenderIntent, Tool, ToolContext};
use serde::Deserialize;
use serde_json::json;
use std::fmt::Write;

/// 正则搜索文件内容的只读工具。
pub struct FsGrep {
    schema: ToolSchema,
}

impl FsGrep {
    /// 创建 `fs.grep` 工具实例。
    #[must_use]
    pub fn new() -> Self {
        let schema = ToolSchema {
            name: "fs.grep".to_string(),
            description: "按正则搜索文件内容（尊重 .gitignore），返回 file:line:content 匹配行；支持上下文行与匹配数上限。"
                .to_string(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "正则表达式。"
                    },
                    "path": {
                        "type": "string",
                        "description": "搜索根目录（相对路径基于工作目录解析），默认工作目录。"
                    },
                    "include": {
                        "type": "string",
                        "description": "文件名 glob 过滤（如 \"*.rs\"），仅搜索匹配文件。"
                    },
                    "context": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "每个匹配行前后各附带的上下文行数（默认 0，类似 grep -C）。"
                    },
                    "head_limit": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "最多返回的匹配行数（超出截断，防止大仓库输出爆炸；默认无限制，仍受全局字节上限约束）。"
                    }
                },
                "required": ["pattern"]
            }),
        };
        Self { schema }
    }
}

impl Default for FsGrep {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Deserialize)]
struct GrepInput {
    pattern: String,
    path: Option<String>,
    include: Option<String>,
    #[serde(default)]
    context: usize,
    head_limit: Option<usize>,
}

/// 正则编译 NFA/DFA 体积上限（2 MiB，防复杂嵌套量词导致编译期内存放大，C-07）。
const MAX_GREP_REGEX_BYTES: usize = 2 * 1024 * 1024;

/// 截断输出并包装为成功结果（walker 循环内提前返回与正常收尾共用）。
fn finish(out: String, max_output_bytes: usize, hit_cap: bool) -> ToolResult {
    let (text, truncated) = truncate_output(out, max_output_bytes);
    let bytes = text.len();
    let mut result = ToolResult::ok_text(text);
    result.metadata.truncated = hit_cap || truncated;
    result.metadata.bytes = bytes;
    result
}

/// 快速跳过二进制文件并有界读取 UTF-8 文本（C-07）：
/// 先探测前 512 字节是否含 NUL (`\0`)，命中立即跳过，避免整文件读入 `.wasm`/`.png`/`.sqlite` 后再因 UTF-8 失败丢弃；
/// 随后通过 `File::take(max_bytes + 1)` 封顶读取，关闭 `metadata()` 与读取之间的 TOCTOU 暴涨窗口。
fn read_text_file_bounded_skip_binary(path: &std::path::Path, max_bytes: usize) -> Option<String> {
    use std::io::Read as _;
    let mut file = std::fs::File::open(path).ok()?;
    let mut probe = [0u8; 512];
    let first_n = file.read(&mut probe).ok()?;
    if probe[..first_n].contains(&0) {
        return None;
    }
    if first_n > max_bytes {
        return None;
    }
    let mut buf = Vec::with_capacity(first_n.max(4096).min(max_bytes));
    buf.extend_from_slice(&probe[..first_n]);
    if first_n > 0 {
        let remaining =
            u64::try_from(max_bytes.saturating_sub(first_n).saturating_add(1)).unwrap_or(u64::MAX);
        file.take(remaining).read_to_end(&mut buf).ok()?;
        if buf.len() > max_bytes || buf[first_n..].contains(&0) {
            return None;
        }
    }
    String::from_utf8(buf).ok()
}

impl Tool for FsGrep {
    fn name(&self) -> &'static str {
        "fs.grep"
    }

    fn schema(&self) -> &ToolSchema {
        &self.schema
    }

    fn side_effect(&self) -> SideEffect {
        SideEffect::None
    }

    // context/head_limit 分支使函数体略超 100 行；拆分反而打断
    // "解析→遍历→格式化"的线性可读性。
    #[allow(clippy::too_many_lines)]
    fn execute(
        &self,
        input: serde_json::Value,
        ctx: &ToolContext,
    ) -> BoxFuture<'_, Result<ToolResult, ToolError>> {
        let workdir = ctx.workdir.clone();
        let max_output_bytes = ctx.max_output_bytes;
        let max_read_bytes = ctx.max_read_bytes;
        let canceller = ctx.canceller.clone();
        Box::pin(async move {
            let args: GrepInput = serde_json::from_value(input)
                .map_err(|e| ToolError::InvalidInput(e.to_string()))?;

            let re = regex::RegexBuilder::new(&args.pattern)
                .size_limit(MAX_GREP_REGEX_BYTES)
                .dfa_size_limit(MAX_GREP_REGEX_BYTES)
                .build()
                .map_err(|e| ToolError::InvalidInput(e.to_string()))?;

            let include_is_path = args
                .include
                .as_deref()
                .is_some_and(|g| g.contains('/') || g.contains('\\'));
            let include_matcher = match args.include {
                Some(g) => {
                    let normalized = g.replace('\\', "/");
                    Some(
                        globset::Glob::new(&normalized)
                            .map_err(|e| ToolError::InvalidInput(e.to_string()))?
                            .compile_matcher(),
                    )
                }
                None => None,
            };

            let base: Utf8PathBuf = match &args.path {
                Some(p) => resolve_path(&workdir, p)?,
                None => workdir.clone(),
            };
            ensure_dir(&base).await?;

            let ctx_lines = args.context;
            let head_limit = args.head_limit;
            // 遍历 + 匹配整体移入阻塞线程池（按路径字典序确定性遍历，防止命中 head_limit/字节上限时结果抖动）。
            let (out, hit_cap) =
                tokio::task::spawn_blocking(move || -> Result<(String, bool), ToolError> {
                    let mut out = String::new();
                    let mut matches_emitted = 0usize;
                    let mut hit_cap = false;
                    let max_file_bytes = u64::try_from(max_read_bytes).unwrap_or(u64::MAX);
                    let walker = ignore::WalkBuilder::new(&base)
                        .sort_by_file_path(std::cmp::Ord::cmp)
                        .build();
                    for entry in walker {
                        if canceller.is_cancelled() {
                            return Err(ToolError::Cancelled);
                        }
                        if out.len() > max_output_bytes {
                            hit_cap = true;
                            break;
                        }
                        let Ok(entry) = entry else {
                            continue;
                        };
                        let Some(ft) = entry.file_type() else {
                            continue;
                        };
                        if !ft.is_file() {
                            continue;
                        }
                        // 跳过无法读取元数据或超大文件（如未忽略的数百 MB 日志/数据文件），fail-closed 防止整文件读入内存 OOM（C-07）。
                        let Ok(meta) = entry.metadata() else {
                            continue;
                        };
                        if meta.len() > max_file_bytes {
                            continue;
                        }
                        let rel = match entry.path().strip_prefix(base.as_std_path()) {
                            Ok(p) => p.to_string_lossy().replace('\\', "/"),
                            Err(_) => entry.path().to_string_lossy().replace('\\', "/"),
                        };
                        if let Some(m) = &include_matcher {
                            let matched = if include_is_path {
                                m.is_match(&rel)
                            } else {
                                let basename = entry
                                    .path()
                                    .file_name()
                                    .map_or_default(|n| n.to_string_lossy());
                                m.is_match(basename.as_ref())
                            };
                            if !matched {
                                continue;
                            }
                        }
                        let Some(content) =
                            read_text_file_bounded_skip_binary(entry.path(), max_read_bytes)
                        else {
                            continue;
                        };
                        // 敏感文件（.env/credentials/*.pem 等）先脱敏再匹配，防止密钥内容经 grep 泄露（C-04）。
                        let path_utf8 =
                            camino::Utf8PathBuf::from_path_buf(entry.path().to_path_buf())
                                .unwrap_or_else(|p| {
                                    camino::Utf8PathBuf::from(p.to_string_lossy().as_ref())
                                });
                        let content = if crate::fs::is_sensitive_path(&path_utf8) {
                            minicoding_core::policy::redact(&content)
                        } else {
                            content
                        };

                        if ctx_lines == 0 {
                            for (i, line) in content.lines().enumerate() {
                                if i.trailing_zeros() >= 8 && canceller.is_cancelled() {
                                    return Err(ToolError::Cancelled);
                                }
                                if re.is_match(line) {
                                    match head_limit {
                                        Some(limit) if matches_emitted >= limit => {
                                            return Ok((out, true));
                                        }
                                        _ => {}
                                    }
                                    let _ = writeln!(out, "{rel}:{}:{}", i + 1, line);
                                    matches_emitted += 1;
                                    if out.len() > max_output_bytes {
                                        return Ok((out, true));
                                    }
                                }
                            }
                        } else {
                            // 带上下文行（grep -C 语义）：先按 head_limit 截断命中行，再合并区间并输出
                            // 完整前后上下文（保证第 N 个命中行仍保留完整 trailing context）。
                            let lines: Vec<&str> = content.lines().collect();
                            let mut matched_lines: Vec<bool> = vec![false; lines.len()];
                            let mut ranges: Vec<(usize, usize)> = Vec::new();
                            let mut file_hits = 0usize;
                            let mut hit_limit_in_file = false;
                            for (i, line) in lines.iter().enumerate() {
                                if i.trailing_zeros() >= 8 && canceller.is_cancelled() {
                                    return Err(ToolError::Cancelled);
                                }
                                if re.is_match(line) {
                                    if let Some(limit) = head_limit
                                        && matches_emitted + file_hits >= limit
                                    {
                                        hit_limit_in_file = true;
                                        break;
                                    }
                                    matched_lines[i] = true;
                                    file_hits += 1;
                                    let start = i.saturating_sub(ctx_lines);
                                    let end = (i + ctx_lines).min(lines.len().saturating_sub(1));
                                    if let Some(last) = ranges.last_mut()
                                        && start <= last.1.saturating_add(1)
                                    {
                                        last.1 = last.1.max(end);
                                    } else {
                                        ranges.push((start, end));
                                    }
                                }
                            }
                            for (start, end) in ranges {
                                for (i, line) in
                                    lines.iter().enumerate().skip(start).take(end - start + 1)
                                {
                                    let is_hit = matched_lines[i];
                                    let marker = if is_hit { ':' } else { '-' };
                                    let _ = writeln!(out, "{rel}:{}{marker}{}", i + 1, line);
                                    if is_hit {
                                        matches_emitted += 1;
                                    }
                                    if out.len() > max_output_bytes {
                                        return Ok((out, true));
                                    }
                                }
                                if end < lines.len().saturating_sub(1) {
                                    let _ = writeln!(out, "--");
                                }
                            }
                            if hit_limit_in_file {
                                return Ok((out, true));
                            }
                        }
                    }
                    Ok((out, hit_cap))
                })
                .await
                .map_err(|e| {
                    ToolError::Io(std::io::Error::other(format!("fs.grep 后台遍历失败: {e}")))
                })??;

            Ok(finish(out, max_output_bytes, hit_cap))
        })
    }

    /// 渲染意图：匹配行（`path:line:content`）→ 通用列表。
    ///
    /// 每行一个 `ListItem`（label=整行）。空结果/解析无关直接返回默认。
    fn render_output(&self, result: &ToolResult) -> RenderIntent {
        match &result.content {
            minicoding_core::model::ToolContent::Text(text) => {
                let items: Vec<ListItem> = text
                    .lines()
                    .filter(|l| !l.is_empty())
                    .map(|l| ListItem {
                        label: l.to_string(),
                        hint: None,
                    })
                    .collect();
                if items.is_empty() {
                    return RenderIntent::default_for(result);
                }
                RenderIntent::List {
                    items,
                    kind: ListKind::Generic,
                }
            }
            _ => RenderIntent::default_for(result),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;
    use minicoding_core::model::{SideEffect, ToolContent, ToolError};
    use minicoding_core::tool::Tool;
    use tempfile::TempDir;

    /// 创建临时 workdir 并返回 `(TempDir, 规范化后的 workdir 路径)`。
    fn make_workdir() -> (TempDir, Utf8PathBuf) {
        let tmp = TempDir::new().expect("create tempdir");
        let canon = Utf8PathBuf::from_path_buf(tmp.path().canonicalize().expect("canonicalize"))
            .expect("utf-8 path");
        (tmp, canon)
    }

    /// 从 `ToolResult` 提取文本内容。
    fn text_of(result: &ToolResult) -> &str {
        match &result.content {
            ToolContent::Text(t) => t,
            _ => panic!("expected text content"),
        }
    }

    #[tokio::test]
    async fn grep_matches_pattern_returns_lines() {
        let (tmp, workdir) = make_workdir();
        std::fs::write(tmp.path().join("a.txt"), "foo\nbar\nfoobar\n").expect("write");
        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsGrep::new();
        let result = tool
            .execute(json!({"pattern": "foo", "path": "."}), &ctx)
            .await
            .expect("grep ok");
        assert!(!result.is_error);
        let text = text_of(&result);
        // 匹配 foo 的行：第 1 行 "foo"、第 3 行 "foobar"
        assert!(text.contains("a.txt:1:foo"));
        assert!(text.contains("a.txt:3:foobar"));
        // "bar" 行不应被字面 "foo" 匹配
        assert!(!text.contains("a.txt:2:"));
    }

    #[tokio::test]
    async fn grep_no_match_returns_empty() {
        let (tmp, workdir) = make_workdir();
        std::fs::write(tmp.path().join("a.txt"), "hello\nworld\n").expect("write");
        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsGrep::new();
        let result = tool
            .execute(json!({"pattern": "nonexistent_pattern", "path": "."}), &ctx)
            .await
            .expect("grep ok");
        assert!(!result.is_error);
        assert!(text_of(&result).is_empty());
    }

    #[tokio::test]
    async fn grep_regex_match_returns_matches() {
        let (tmp, workdir) = make_workdir();
        std::fs::write(tmp.path().join("a.txt"), "abc123\ndef456\nxyz\n").expect("write");
        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsGrep::new();
        // 正则：字母后跟数字
        let result = tool
            .execute(json!({"pattern": "[a-z]+[0-9]+", "path": "."}), &ctx)
            .await
            .expect("grep ok");
        let text = text_of(&result);
        assert!(text.contains("a.txt:1:abc123"));
        assert!(text.contains("a.txt:2:def456"));
        // 第 3 行 "xyz" 不匹配
        assert!(!text.contains("a.txt:3:"));
    }

    #[tokio::test]
    async fn grep_multiple_files_returns_all_matches() {
        let (tmp, workdir) = make_workdir();
        std::fs::write(tmp.path().join("a.txt"), "target\n").expect("write");
        std::fs::write(tmp.path().join("b.txt"), "target line\n").expect("write");
        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsGrep::new();
        let result = tool
            .execute(json!({"pattern": "target", "path": "."}), &ctx)
            .await
            .expect("grep ok");
        let text = text_of(&result);
        assert!(text.contains("a.txt:1:target"));
        assert!(text.contains("b.txt:1:target line"));
    }

    #[tokio::test]
    async fn grep_nonexistent_path_returns_not_found() {
        let (_tmp, workdir) = make_workdir();
        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsGrep::new();
        let err = tool
            .execute(json!({"pattern": "foo", "path": "no_such_dir"}), &ctx)
            .await
            .unwrap_err();
        // ensure_dir 对不存在目录返回 NotFound
        assert!(
            matches!(err, ToolError::NotFound(_)),
            "expected NotFound, got {err:?}"
        );
    }

    #[tokio::test]
    async fn grep_invalid_regex_returns_invalid_input() {
        let (_tmp, workdir) = make_workdir();
        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsGrep::new();
        // 未闭合的字符类
        let err = tool
            .execute(json!({"pattern": "[unclosed", "path": "."}), &ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput(_)));
    }

    #[tokio::test]
    async fn grep_include_filter_restricts_files() {
        let (tmp, workdir) = make_workdir();
        std::fs::write(tmp.path().join("a.rs"), "match\n").expect("write");
        std::fs::write(tmp.path().join("b.txt"), "match\n").expect("write");
        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsGrep::new();
        let result = tool
            .execute(
                json!({"pattern": "match", "path": ".", "include": "*.rs"}),
                &ctx,
            )
            .await
            .expect("grep ok");
        let text = text_of(&result);
        // 只搜索 *.rs 文件
        assert!(text.contains("a.rs:1:match"));
        assert!(!text.contains("b.txt"));
    }

    #[tokio::test]
    async fn grep_default_path_is_workdir() {
        let (tmp, workdir) = make_workdir();
        std::fs::write(tmp.path().join("a.txt"), "findme\n").expect("write");
        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsGrep::new();
        // 省略 path → 默认 workdir
        let result = tool
            .execute(json!({"pattern": "findme"}), &ctx)
            .await
            .expect("grep ok");
        assert!(text_of(&result).contains("a.txt:1:findme"));
    }

    #[tokio::test]
    async fn grep_context_lines_included() {
        let (tmp, workdir) = make_workdir();
        std::fs::write(tmp.path().join("a.txt"), "l1\nl2\nHIT\nl4\nl5\n").expect("write");
        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsGrep::new();
        let result = tool
            .execute(json!({"pattern": "HIT", "path": ".", "context": 1}), &ctx)
            .await
            .expect("grep ok");
        let text = text_of(&result);
        // 命中行用 ':'，上下文行用 '-'（grep -C 惯例）
        assert!(text.contains("a.txt:2-l2"));
        assert!(text.contains("a.txt:3:HIT"));
        assert!(text.contains("a.txt:4-l4"));
        assert!(!text.contains("a.txt:1-"));
        assert!(!text.contains("a.txt:5-"));
    }

    #[tokio::test]
    async fn grep_head_limit_truncates_matches() {
        let (tmp, workdir) = make_workdir();
        std::fs::write(tmp.path().join("a.txt"), "m1\nm2\nm3\n").expect("write");
        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsGrep::new();
        let result = tool
            .execute(
                json!({"pattern": "m[0-9]", "path": ".", "head_limit": 2}),
                &ctx,
            )
            .await
            .expect("grep ok");
        let text = text_of(&result);
        assert!(text.contains("a.txt:1:m1"));
        assert!(text.contains("a.txt:2:m2"));
        assert!(
            !text.contains("a.txt:3:m3"),
            "超出 head_limit 的匹配应被截断"
        );
        assert!(
            result.metadata.truncated,
            "命中 head_limit 截断时 metadata.truncated 必须为 true"
        );
    }

    #[tokio::test]
    async fn grep_rejects_oversized_compiled_regex() {
        let (_tmp, workdir) = make_workdir();
        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsGrep::new();
        // 巨大重复量词展开会超过 2 MiB 编译上限，应以 InvalidInput 拒绝而非 OOM
        let err = tool
            .execute(json!({"pattern": "a{1000}{1000}"}), &ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput(_)));
    }

    #[test]
    fn grep_side_effect_is_none() {
        let tool = FsGrep::new();
        assert_eq!(tool.side_effect(), SideEffect::None);
        assert!(tool.is_read_only());
    }

    #[test]
    fn grep_schema_name_correct() {
        let tool = FsGrep::new();
        assert_eq!(tool.name(), "fs.grep");
        assert_eq!(tool.schema().name, "fs.grep");
    }

    #[tokio::test]
    async fn grep_missing_pattern_returns_invalid_input() {
        let (_tmp, workdir) = make_workdir();
        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsGrep::new();
        let err = tool.execute(json!({"path": "."}), &ctx).await.unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput(_)));
    }

    #[test]
    fn render_output_projects_match_lines_to_list() {
        // fs.grep 匹配行（path:line:content）→ List{Generic}。
        let tool = FsGrep::new();
        let result = ToolResult::ok_text("a.rs:3:pub fn main()\nb.rs:1:use std::fmt");
        match tool.render_output(&result) {
            RenderIntent::List { items, kind } => {
                assert_eq!(kind, ListKind::Generic);
                assert_eq!(items.len(), 2);
                assert_eq!(items[0].label, "a.rs:3:pub fn main()");
                assert_eq!(items[1].label, "b.rs:1:use std::fmt");
            }
            other => panic!("expected List, got {other:?}"),
        }
    }

    #[test]
    fn render_output_empty_text_falls_back_to_default() {
        // 空结果 → 默认文本直出（回归保底）。
        let tool = FsGrep::new();
        let result = ToolResult::ok_text(String::new());
        match tool.render_output(&result) {
            RenderIntent::Text { .. } => {}
            other => panic!("expected Text fallback, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn grep_context_with_head_limit_preserves_trailing_context() {
        let (_tmp, workdir) = make_workdir();
        std::fs::write(
            workdir.join("sample.txt").as_std_path(),
            "before_ctx\nHIT_ONE\nafter_ctx\nspacer\nHIT_TWO\nafter_two\n",
        )
        .unwrap();
        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsGrep::new();
        let res = tool
            .execute(
                json!({"pattern": "HIT_", "context": 1, "head_limit": 1}),
                &ctx,
            )
            .await
            .expect("grep ok");
        let text = text_of(&res);
        assert!(text.contains("before_ctx"), "{text}");
        assert!(text.contains("HIT_ONE"), "{text}");
        assert!(
            text.contains("after_ctx"),
            "应保留第 1 个命中的后置上下文: {text}"
        );
        assert!(
            !text.contains("HIT_TWO"),
            "超过 head_limit=1 不应输出第 2 个命中: {text}"
        );
    }

    #[tokio::test]
    async fn grep_include_supports_relative_path_glob_and_forward_slashes() {
        let (_tmp, workdir) = make_workdir();
        std::fs::create_dir_all(workdir.join("src/nested").as_std_path()).unwrap();
        std::fs::create_dir_all(workdir.join("other").as_std_path()).unwrap();
        std::fs::write(
            workdir.join("src/nested/mod.rs").as_std_path(),
            "pub fn target_needle() {}\n",
        )
        .unwrap();
        std::fs::write(
            workdir.join("other/skip.rs").as_std_path(),
            "pub fn target_needle() {}\n",
        )
        .unwrap();
        let ctx = ToolContext::new(workdir, "test".to_string());
        let tool = FsGrep::new();
        let res = tool
            .execute(
                json!({"pattern": "target_needle", "include": "src/**/*.rs"}),
                &ctx,
            )
            .await
            .expect("grep ok");
        let text = text_of(&res);
        assert!(text.contains("src/nested/mod.rs:1:"), "{text}");
        assert!(!text.contains("other/skip.rs"), "{text}");
        assert!(!text.contains('\\'), "relative paths must use '/': {text}");
    }
}
