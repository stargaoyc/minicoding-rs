//! `ProjectDocLoader` 实现：从 `repo_root` 到 `cwd` 逐级加载项目文档（见 `docs/data-model.md`）。
//!
//! 设计要点：
//! - **分层加载**：从 `repo_root` 逐级向下走到 `cwd`，每级按优先级
//!   （`AGENTS.md` > `CLAUDE.md` > `.cursorrules`）取首个命中文件；
//! - **全局层**：可选在分层链头部插入 `$MINICODING_HOME/AGENTS.md`
//!   （见 [`crate::global_agents_path`]），来源标注 `# source: <global>`，
//!   经 `with_global_layer_from_env` 显式启用（测试路径默认关闭，保证封闭性）；
//! - **安全边界（C-03 / C-04 / C-07）**：
//!   - 顶层项目文档及 `@import` 展开目标均须经 `canonicalize_within` 落在边界目录内并拒绝敏感文件，
//!     防恶意仓库借符号链接 `AGENTS.md -> ~/.ssh/id_rsa` 窃取工作区外宿主机文件；
//!   - 递归深度 ≤ [`MAX_IMPORT_DEPTH`]，环检测经 canonicalize 后集合判定，输出经 `policy::redact` 脱敏；
//! - **截断**：累计超过 `max_bytes`（默认 32 KiB）时静默截断末尾并标注 `[... truncated]`；
//! - **skip**：Explore/Plan 子 Agent 通过 `skip` 跳过加载，保持廉价。

use super::fallback::find_project_doc;
use camino::{Utf8Path, Utf8PathBuf};
use minicoding_core::memory::ProjectDocLoader;
use minicoding_core::model::MemoryError;
use minicoding_core::otel::span_name;
use minicoding_core::provider::BoxFuture;
use std::collections::HashSet;
use time::OffsetDateTime;
use tokio::fs;

/// 默认项目文档最大字节数（32 KiB）。
pub const DEFAULT_PROJECT_DOC_MAX_BYTES: usize = 32_768;

/// 截断标注（追加到截断内容末尾）。
const TRUNCATED_MARKER: &str = "\n[... truncated]";

/// @import 行前缀（允许缩进；目标为相对或绝对路径）。
const IMPORT_PREFIX: &str = "@import ";

/// @import 最大递归深度（含顶层文件的直接 import 共 3 层间接展开）。
pub const MAX_IMPORT_DEPTH: usize = 3;

/// @import 超深跳过标注。
const IMPORT_SKIP_DEPTH: &str = "<!-- import skipped: depth -->";
/// @import 环引用跳过标注。
const IMPORT_SKIP_CYCLE: &str = "<!-- import skipped: cycle -->";
/// `@import` 目标越出 `base_dir`（绝对路径 / `..` 逃逸）跳过标注。
const IMPORT_SKIP_OUTSIDE: &str = "<!-- import skipped: outside base dir -->";
/// 单次加载 `@import` 总数上限——恶意仓库
/// 可写数千行 import 灌爆 I/O 与上下文，超限跳过标注。
const IMPORT_SKIP_LIMIT: &str = "<!-- import skipped: import limit -->";
/// 单次 `load`/`load_sync` 允许的 `@import` 展开总数。
const MAX_IMPORTS: usize = 64;
/// 单个项目文档或 `@import` 目标文件的最大读取字节数（256 KiB，防恶意超大文件 OOM，C-07）。
const MAX_DOC_FILE_BYTES: u64 = 256 * 1024;
/// `@import` 目标为敏感文件（`.env*`/`credentials`/`*.pem` 等）时的跳过标注（C-04）。
const IMPORT_SKIP_SENSITIVE: &str = "<!-- import skipped: sensitive file -->";
/// `@import` 目标超过单文件上限时的跳过标注（C-07）。
const IMPORT_SKIP_TOO_LARGE: &str = "<!-- import skipped: file too large -->";
/// @import 目标缺失/不可读跳过标注。
fn import_skip_unreadable(path: &Utf8Path) -> String {
    format!("<!-- import skipped: not found ({path}) -->")
}

/// 解析 @import 行的目标路径；非 import 行返回 `None`。
fn parse_import_line(line: &str) -> Option<String> {
    let rest = line.trim().strip_prefix(IMPORT_PREFIX)?.trim();
    (!rest.is_empty()).then(|| rest.trim_matches('"').trim_matches('\'').to_string())
}

/// 规范化 key（环检测用）：优先 filesystem canonicalize，失败退化为词法绝对路径。
fn canonical_key(path: &Utf8Path) -> String {
    match std::fs::canonicalize(path) {
        Ok(p) => p.to_string_lossy().into_owned(),
        Err(_) if path.is_absolute() => path.to_string(),
        Err(_) => Utf8PathBuf::from(".").join(path).to_string(),
    }
}

/// Component-level containment check after symmetric lexical normalization of both paths.
fn path_within(dir: &Utf8Path, base: &Utf8Path) -> bool {
    let norm_dir = resolve_lexical(dir);
    let norm_base = resolve_lexical(base);
    let d: Vec<_> = norm_dir.components().collect();
    let b: Vec<_> = norm_base.components().collect();
    d.len() >= b.len() && d[..b.len()] == b[..]
}

/// Canonicalize both `target` and `base_dir` to resolve symlinks and `..`, then verify containment.
///
/// Returns `Some(canonical_target)` when inside `base_dir`, or `None` if missing/unreadable/escaped.
fn canonicalize_within(target: &Utf8Path, base_dir: &Utf8Path) -> Option<Utf8PathBuf> {
    let canon_target = std::fs::canonicalize(target.as_std_path()).ok()?;
    let canon_target = Utf8PathBuf::from_path_buf(canon_target).ok()?;
    let canon_base = std::fs::canonicalize(base_dir.as_std_path()).ok()?;
    let canon_base = Utf8PathBuf::from_path_buf(canon_base).ok()?;
    path_within(&canon_target, &canon_base).then_some(canon_target)
}

/// 词法规范化路径：消解 `.`/`..` 段，不触碰文件系统、不解 symlink。
///
/// `..` 弹出上一段（栈空时保留 `..`，与 `core::util::normalize_lexical_rel_path`
/// 语义一致）；`RootDir` 重置栈并标记绝对路径。仅用于包含判定，不改变
/// `read_to_string` 的目标路径语义（读失败仍走 not-found 分支）。
fn resolve_lexical(path: &Utf8Path) -> Utf8PathBuf {
    use camino::Utf8Component;
    let mut prefix: Option<String> = None;
    let mut has_root = false;
    let mut parts: Vec<&str> = Vec::new();
    for comp in path.components() {
        match comp {
            Utf8Component::CurDir => {}
            Utf8Component::ParentDir => {
                if parts.last().is_some_and(|p| *p != "..") {
                    parts.pop();
                } else if !has_root && prefix.is_none() {
                    parts.push("..");
                }
            }
            Utf8Component::Normal(s) => parts.push(s),
            Utf8Component::RootDir => {
                has_root = true;
                parts.clear();
            }
            Utf8Component::Prefix(p) => {
                prefix = Some(p.as_str().to_string());
                parts.clear();
            }
        }
    }
    let mut out = match (prefix, has_root) {
        (Some(p), true) => Utf8PathBuf::from(format!("{p}{}", std::path::MAIN_SEPARATOR)),
        (Some(p), false) => Utf8PathBuf::from(p),
        (None, true) => Utf8PathBuf::from(std::path::MAIN_SEPARATOR_STR),
        (None, false) => Utf8PathBuf::new(),
    };
    for part in parts {
        out.push(part);
    }
    out
}

/// 项目文档加载器实现。
///
/// 从 `repo_root` 逐级向下走到 `cwd`，每级目录按优先级
/// （`AGENTS.md` > `CLAUDE.md` > `.cursorrules`）取首个命中文件，拼接为单一字符串。
/// 拼接时以 `---` 分隔并标注来源路径；累计超过 `max_bytes` 时静默截断末尾并标注
/// `[... truncated]`。
///
/// `skip` 为 `true` 时（Explore/Plan 子 Agent）返回空串，不读取任何文件，保持子 Agent 廉价。
pub struct ProjectDocLoaderImpl {
    /// 仓库根目录（分层加载的起点）。
    repo_root: Utf8PathBuf,
    /// 当前工作目录（分层加载的终点）。
    cwd: Utf8PathBuf,
    /// 累计字节上限（默认 32 KiB）。
    max_bytes: usize,
    /// 子 Agent 跳过标志。
    skip: bool,
    /// 全局层文件（默认 `None`；`with_global_layer_from_env` 启用）。
    ///
    /// 显式 opt-in 而非构造即读 env：保证既有测试封闭性（不受开发机
    /// `~/.minicoding/AGENTS.md` 存在与否影响），生产路径由 builder 打开。
    global_layer: Option<Utf8PathBuf>,
}

impl ProjectDocLoaderImpl {
    /// 构造加载器，`max_bytes` 默认 32 KiB，`skip` 默认 `false`，全局层默认关闭。
    ///
    /// `repo_root` 与 `cwd` 应为一致形式（同为规范化或同非规范化路径）；
    /// 若 `cwd` 不在 `repo_root` 之下，加载时退化为仅读取 `cwd` 一级。
    #[must_use]
    pub fn new(repo_root: Utf8PathBuf, cwd: Utf8PathBuf) -> Self {
        Self {
            repo_root,
            cwd,
            max_bytes: DEFAULT_PROJECT_DOC_MAX_BYTES,
            skip: false,
            global_layer: None,
        }
    }

    /// 设置最大字节数（builder）。
    #[must_use]
    pub fn with_max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// 设置 skip 标志（builder）。`true` 时 `load` 直接返回空串。
    #[must_use]
    pub fn with_skip(mut self, skip: bool) -> Self {
        self.skip = skip;
        self
    }

    /// 设置全局层文件（B4 builder）。`Some(path)` 时作为分层链头部注入，
    /// 来源标注 `# source: <global>`。
    #[must_use]
    pub fn with_global_layer(mut self, path: Option<Utf8PathBuf>) -> Self {
        self.global_layer = path;
        self
    }

    /// 从环境解析全局层（B4 builder）：`$MINICODING_HOME/AGENTS.md` 存在才启用。
    #[must_use]
    pub fn with_global_layer_from_env(self) -> Self {
        self.with_global_layer(crate::global_agents_path())
    }

    /// 计算从 `repo_root` 到 `cwd` 的目录链（含两端，root 在前）。
    ///
    /// `cwd` 等于 `repo_root` 时返回 `[cwd]`；`cwd` 不在 `repo_root` 之下时
    /// 退化为 `[cwd]`（仅读取 cwd 一级，不向上回溯 `repo_root`）。
    ///
    /// 包含性判定用**组件级**比较——裸字符串
    /// `starts_with` 会把 `/repo2`（兄弟目录）误判为 `/repo` 的子目录，且
    /// 尾斜杠形态不匹配时退化到 cwd 单级；最坏情况沿 parent 链一路加载到
    /// 文件系统根的 AGENTS.md。
    fn dir_chain(&self) -> Vec<Utf8PathBuf> {
        if self.cwd.as_str() == self.repo_root.as_str() {
            return vec![self.cwd.clone()];
        }
        if !path_within(&self.cwd, &self.repo_root) {
            return vec![self.cwd.clone()];
        }
        let mut chain = Vec::new();
        let mut current: &Utf8Path = self.cwd.as_path();
        loop {
            chain.push(current.to_owned());
            if current.as_str() == self.repo_root.as_str() {
                break;
            }
            match current.parent() {
                Some(p) => current = p,
                None => break,
            }
        }
        chain.reverse();
        chain
    }

    /// 本次分层加载的有效边界根目录：`cwd` 位于 `repo_root` 内时为 `repo_root`，
    /// 退化为单级 `cwd` 时为 `cwd` 本身（确保顶层文档与 `@import` 始终受同一边界约束）。
    fn effective_root(&self) -> &Utf8Path {
        if path_within(&self.cwd, &self.repo_root) {
            self.repo_root.as_path()
        } else {
            self.cwd.as_path()
        }
    }

    /// 同步加载项目文档（builder 启动期用，tokio runtime 未创建）。
    ///
    /// 与 `load` 同语义，但用 `std::fs` 同步读取。失败时返回 `MemoryError`，
    /// 单个文件读取失败时跳过（best effort，与 async 版一致）。全局层（如启用）
    /// 在分层链之前注入，来源标注 `# source: <global>`；各文件内容先经
    /// `expand_imports_sync` 预处理。
    ///
    /// # Errors
    /// 路径解析失败时返回错误；单个文件读取失败时跳过而非报错。
    pub fn load_sync(&self) -> Result<String, MemoryError> {
        if self.skip {
            return Ok(String::new());
        }

        let mut parts: Vec<String> = Vec::new();

        // B4 全局层：链头注入（root 之前），来源标注固定为 `<global>`。
        if let Some(global_path) = &self.global_layer {
            let global_dir = global_path.parent().unwrap_or_else(|| Utf8Path::new("."));
            let sym_ok = std::fs::symlink_metadata(global_path.as_std_path())
                .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file());
            let over_limit =
                std::fs::metadata(global_path).is_ok_and(|m| m.len() > MAX_DOC_FILE_BYTES);
            if !sym_ok {
                tracing::warn!("skip symlink or non-file global AGENTS.md {}", global_path);
            } else if over_limit {
                tracing::warn!("skip oversized global AGENTS.md {}", global_path);
            } else {
                match minicoding_core::util::read_file_strict_bounded_utf8(
                    global_path.as_std_path(),
                    usize::try_from(MAX_DOC_FILE_BYTES).unwrap_or(256 * 1024),
                ) {
                    Ok(content) => {
                        let mut visited = HashSet::new();
                        visited.insert(canonical_key(global_path));
                        let mut remaining = MAX_IMPORTS;
                        let expanded = expand_imports_sync(
                            &content,
                            global_dir,
                            0,
                            &mut visited,
                            global_dir,
                            &mut remaining,
                        );
                        push_part(&mut parts, &expanded, "<global>", self.repo_root.as_str());
                    }
                    // 全局层不可读不阻塞项目层加载（best effort）。
                    Err(e) => {
                        tracing::warn!("skip unreadable global AGENTS.md {}: {e}", global_path);
                    }
                }
            }
        }

        let effective_root = self.effective_root();
        for dir in self.dir_chain() {
            let Some(path) = find_project_doc(&dir) else {
                continue;
            };
            // C-03 / C-04：顶层项目文档须经 canonicalize_within 校验落在有效边界目录内且非敏感文件，
            // 允许仓内合理软链（如 CLAUDE.md -> AGENTS.md），阻断借符号链接窃取外部宿主机文件。
            let Some(resolved) = canonicalize_within(&path, effective_root) else {
                tracing::warn!("skip project doc escaping root via symlink: {}", path);
                continue;
            };
            if minicoding_core::policy::is_sensitive_path(&resolved) {
                tracing::warn!("skip sensitive project doc target: {}", path);
                continue;
            }
            if std::fs::metadata(&resolved).is_ok_and(|m| m.len() > MAX_DOC_FILE_BYTES) {
                tracing::warn!("skip oversized project doc {}", path);
                continue;
            }
            let content = match minicoding_core::util::read_file_strict_bounded_utf8(
                resolved.as_std_path(),
                usize::try_from(MAX_DOC_FILE_BYTES).unwrap_or(256 * 1024),
            ) {
                Ok(c) => c,
                Err(e) => {
                    tracing::warn!("skip unreadable project doc {}: {e}", path);
                    continue;
                }
            };
            let mut visited = HashSet::new();
            visited.insert(canonical_key(&resolved));
            let mut remaining = MAX_IMPORTS;
            let expanded = expand_imports_sync(
                &content,
                resolved.parent().unwrap_or_else(|| Utf8Path::new(".")),
                0,
                &mut visited,
                effective_root,
                &mut remaining,
            );
            push_part(
                &mut parts,
                &expanded,
                path.as_str(),
                effective_root.as_str(),
            );
        }

        Ok(merge_parts(&parts, self.max_bytes))
    }
}

/// 展开一节内容并追加到 parts（来源标注优先相对 `repo_root`）。
///
///  对真实文件来源附加最后修改时间（`# modified: <RFC3339>`）——AGENTS.md
/// 是静态文档会随代码演进而过时，模型注入时可见修改时间，对长期未更新的指令层
/// 保持审慎（过时的指令层比没有更危险）。`<global>`/不可读等非文件来源不加。
fn push_part(parts: &mut Vec<String>, content: &str, source: &str, repo_root: &str) {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return;
    }
    let rel = Utf8Path::new(source)
        .strip_prefix(repo_root)
        .map_or_else(|_| source.to_string(), ToString::to_string);
    //  附加源文件 mtime（仅真实文件；`<global>` 等非文件来源跳过）
    let modified = std::fs::metadata(source).ok().and_then(|md| {
        md.modified().ok().and_then(|t| {
            OffsetDateTime::from(t)
                .format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
    });
    match modified {
        Some(ts) => parts.push(format!("# source: {rel}\n# modified: {ts}\n\n{trimmed}")),
        None => parts.push(format!("# source: {rel}\n\n{trimmed}")),
    }
}

/// 合并 parts、执行 C-04 凭证脱敏并按 `max_bytes` 截断（char 边界安全）。
fn merge_parts(parts: &[String], max_bytes: usize) -> String {
    if parts.is_empty() {
        return String::new();
    }
    let merged = minicoding_core::policy::redact(&parts.join("\n\n---\n\n"));
    if merged.len() <= max_bytes {
        return merged;
    }
    let mut end = max_bytes.min(merged.len());
    while end > 0 && !merged.is_char_boundary(end) {
        end -= 1;
    }
    let mut truncated = String::from(&merged[..end]);
    truncated.push_str(TRUNCATED_MARKER);
    truncated
}

/// 同步 `@import` 展开：将行首 `@import <path>` 替换为受边界约束的目标文件内容并递归展开。
///
/// 安全与边界约束：
/// - 相对路径基于当前文件所在目录，经 `canonicalize_within` 强制落在 `base_dir` 内并过滤敏感路径（C-03/C-04）；
/// - 深度受 [`MAX_IMPORT_DEPTH`]、总数受 [`MAX_IMPORTS`]、单文件受 [`MAX_DOC_FILE_BYTES`] 约束（C-07）；
/// - 环引用或缺失文件仅插入 HTML 注释占位，不中断其余内容。
pub fn expand_imports_sync<S: std::hash::BuildHasher>(
    content: &str,
    cur_dir: &Utf8Path,
    depth: usize,
    visited: &mut HashSet<String, S>,
    base_dir: &Utf8Path,
    remaining: &mut usize,
) -> String {
    let mut out = String::with_capacity(content.len());
    for line in content.lines() {
        match parse_import_line(line) {
            None => {
                out.push_str(line);
                out.push('\n');
            }
            Some(target) => {
                if depth >= MAX_IMPORT_DEPTH {
                    out.push_str(IMPORT_SKIP_DEPTH);
                    out.push('\n');
                    continue;
                }
                if *remaining == 0 {
                    out.push_str(IMPORT_SKIP_LIMIT);
                    out.push('\n');
                    continue;
                }
                let target_path = if Utf8Path::new(&target).is_absolute() {
                    Utf8PathBuf::from(&target)
                } else {
                    cur_dir.join(&target)
                };
                // Enforce containment via symmetric canonicalization (resolves symlinks and platform prefixes).
                let Some(resolved) = canonicalize_within(&target_path, base_dir) else {
                    if target_path.exists() {
                        out.push_str(IMPORT_SKIP_OUTSIDE);
                    } else {
                        out.push_str(&import_skip_unreadable(&target_path));
                    }
                    out.push('\n');
                    continue;
                };
                if minicoding_core::policy::is_sensitive_path(&resolved) {
                    out.push_str(IMPORT_SKIP_SENSITIVE);
                    out.push('\n');
                    continue;
                }
                if std::fs::metadata(&resolved).is_ok_and(|m| m.len() > MAX_DOC_FILE_BYTES) {
                    out.push_str(IMPORT_SKIP_TOO_LARGE);
                    out.push('\n');
                    continue;
                }
                let key = canonical_key(&resolved);
                if !visited.insert(key) {
                    out.push_str(IMPORT_SKIP_CYCLE);
                    out.push('\n');
                    continue;
                }
                *remaining -= 1;
                if let Ok(inner) = minicoding_core::util::read_file_strict_bounded_utf8(
                    resolved.as_std_path(),
                    usize::try_from(MAX_DOC_FILE_BYTES).unwrap_or(256 * 1024),
                ) {
                    let inner_dir = resolved.parent().unwrap_or_else(|| Utf8Path::new("."));
                    out.push_str(&expand_imports_sync(
                        inner.trim_end(),
                        inner_dir,
                        depth + 1,
                        visited,
                        base_dir,
                        remaining,
                    ));
                    out.push('\n');
                } else {
                    out.push_str(&import_skip_unreadable(&resolved));
                    out.push('\n');
                }
            }
        }
    }
    out
}

/// 异步 `@import` 展开：与 [`expand_imports_sync`] 保持一致的边界、深度、环检测与标注语义。
async fn expand_imports_async<S: std::hash::BuildHasher>(
    content: &str,
    cur_dir: &Utf8Path,
    depth: usize,
    visited: &mut HashSet<String, S>,
    base_dir: &Utf8Path,
    remaining: &mut usize,
) -> String {
    let mut out = String::with_capacity(content.len());
    for line in content.lines() {
        match parse_import_line(line) {
            None => {
                out.push_str(line);
                out.push('\n');
            }
            Some(target) => {
                if depth >= MAX_IMPORT_DEPTH {
                    out.push_str(IMPORT_SKIP_DEPTH);
                    out.push('\n');
                    continue;
                }
                if *remaining == 0 {
                    out.push_str(IMPORT_SKIP_LIMIT);
                    out.push('\n');
                    continue;
                }
                let target_path = if Utf8Path::new(&target).is_absolute() {
                    Utf8PathBuf::from(&target)
                } else {
                    cur_dir.join(&target)
                };
                // Enforce containment via symmetric canonicalization (same invariant as sync loader).
                let Some(resolved) = canonicalize_within(&target_path, base_dir) else {
                    if target_path.exists() {
                        out.push_str(IMPORT_SKIP_OUTSIDE);
                    } else {
                        out.push_str(&import_skip_unreadable(&target_path));
                    }
                    out.push('\n');
                    continue;
                };
                if minicoding_core::policy::is_sensitive_path(&resolved) {
                    out.push_str(IMPORT_SKIP_SENSITIVE);
                    out.push('\n');
                    continue;
                }
                if fs::metadata(&resolved)
                    .await
                    .is_ok_and(|m| m.len() > MAX_DOC_FILE_BYTES)
                {
                    out.push_str(IMPORT_SKIP_TOO_LARGE);
                    out.push('\n');
                    continue;
                }
                let key = canonical_key(&resolved);
                if !visited.insert(key) {
                    out.push_str(IMPORT_SKIP_CYCLE);
                    out.push('\n');
                    continue;
                }
                *remaining -= 1;
                if let Ok(inner) = minicoding_core::util::read_file_strict_bounded_utf8_async(
                    resolved.as_std_path(),
                    usize::try_from(MAX_DOC_FILE_BYTES).unwrap_or(256 * 1024),
                )
                .await
                {
                    let inner_dir = resolved.parent().unwrap_or_else(|| Utf8Path::new("."));
                    // 递归 async fn 需显式 boxing（E0733）。
                    let expanded = Box::pin(expand_imports_async(
                        inner.trim_end(),
                        inner_dir,
                        depth + 1,
                        visited,
                        base_dir,
                        remaining,
                    ))
                    .await;
                    out.push_str(&expanded);
                    out.push('\n');
                } else {
                    out.push_str(&import_skip_unreadable(&resolved));
                    out.push('\n');
                }
            }
        }
    }
    out
}

impl ProjectDocLoader for ProjectDocLoaderImpl {
    #[tracing::instrument(skip(self), fields(otel.name = span_name::MEMORY_LOAD, memory.type = "project_doc"))]
    fn load(&self) -> BoxFuture<'_, Result<String, MemoryError>> {
        Box::pin(async move {
            if self.skip {
                return Ok(String::new());
            }

            let mut parts: Vec<String> = Vec::new();

            // 全局层：链头注入（与 load_sync 同语义，拒绝符号链接）。
            if let Some(global_path) = &self.global_layer {
                let global_dir = global_path.parent().unwrap_or_else(|| Utf8Path::new("."));
                let sym_ok = fs::symlink_metadata(global_path.as_std_path())
                    .await
                    .is_ok_and(|m| !m.file_type().is_symlink() && m.is_file());
                let over_limit = fs::metadata(global_path)
                    .await
                    .is_ok_and(|m| m.len() > MAX_DOC_FILE_BYTES);
                if !sym_ok {
                    tracing::warn!("skip symlink or non-file global AGENTS.md {}", global_path);
                } else if over_limit {
                    tracing::warn!("skip oversized global AGENTS.md {}", global_path);
                } else {
                    match minicoding_core::util::read_file_strict_bounded_utf8_async(
                        global_path.as_std_path(),
                        usize::try_from(MAX_DOC_FILE_BYTES).unwrap_or(256 * 1024),
                    )
                    .await
                    {
                        Ok(content) => {
                            let mut visited = HashSet::new();
                            visited.insert(canonical_key(global_path));
                            let mut remaining = MAX_IMPORTS;
                            let expanded = expand_imports_async(
                                &content,
                                global_dir,
                                0,
                                &mut visited,
                                global_dir,
                                &mut remaining,
                            )
                            .await;
                            push_part(&mut parts, &expanded, "<global>", self.repo_root.as_str());
                        }
                        Err(e) => {
                            tracing::warn!("skip unreadable global AGENTS.md {}: {e}", global_path);
                        }
                    }
                }
            }

            let effective_root = self.effective_root();
            for dir in self.dir_chain() {
                let Some(path) = find_project_doc(&dir) else {
                    continue;
                };
                let Some(resolved) = canonicalize_within(&path, effective_root) else {
                    tracing::warn!("skip project doc escaping root via symlink: {}", path);
                    continue;
                };
                if minicoding_core::policy::is_sensitive_path(&resolved) {
                    tracing::warn!("skip sensitive project doc target: {}", path);
                    continue;
                }
                if fs::metadata(&resolved)
                    .await
                    .is_ok_and(|m| m.len() > MAX_DOC_FILE_BYTES)
                {
                    tracing::warn!("skip oversized project doc {}", path);
                    continue;
                }
                let content = match minicoding_core::util::read_file_strict_bounded_utf8_async(
                    resolved.as_std_path(),
                    usize::try_from(MAX_DOC_FILE_BYTES).unwrap_or(256 * 1024),
                )
                .await
                {
                    Ok(c) => c,
                    Err(e) => {
                        tracing::warn!("skip unreadable project doc {}: {e}", path);
                        continue;
                    }
                };
                let mut visited = HashSet::new();
                visited.insert(canonical_key(&resolved));
                let mut remaining = MAX_IMPORTS;
                let expanded = expand_imports_async(
                    &content,
                    resolved.parent().unwrap_or_else(|| Utf8Path::new(".")),
                    0,
                    &mut visited,
                    effective_root,
                    &mut remaining,
                )
                .await;
                push_part(
                    &mut parts,
                    &expanded,
                    path.as_str(),
                    effective_root.as_str(),
                );
            }

            Ok(merge_parts(&parts, self.max_bytes))
        })
    }
}

#[cfg(test)]
#[path = "loader_tests.rs"]
mod tests;
