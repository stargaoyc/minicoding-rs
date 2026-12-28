//! 终端双前端（CLI REPL 与 TUI）共享展示、权限提示与历史持久化抽象（RFC-0006 Track 4）。
//!
//! 保留 CLI REPL（无 alternate-screen 回退）与 TUI（全屏 `ratatui`）双前端，但将两者共用逻辑收口于此：
//! - 有界 `0600` 输入历史读写（[`load_input_history`] / [`save_input_history`] / [`normalize_history_lines`]）；
//! - 权限选项文案、快捷键提示、风险标签与 Diff 预览行分类（[`permission_option_label`] /
//!   [`permission_shortcuts_hint`] / [`permission_risk_label`] / [`classify_diff_line`]）；
//! - 会话状态摘要与 Token 计量格式化（[`format_session_status`] / [`format_tokens_summary`]）。

use crate::paths;
use crate::policy::{PermissionMode, PromptOption, Risk};
use crate::util::fs_private::write_private;
use camino::Utf8Path;
use std::io;

/// 终端输入历史默认容量上限（内存与持久化文件同步裁剪，防无限增长）。
pub const INPUT_HISTORY_LIMIT: usize = 200;

/// Diff 预览行语义分类（供 CLI ANSI 渲染与 TUI `ratatui::Style` 渲染共享）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    Added,
    Removed,
    Hunk,
    Context,
}

/// 判定 unified diff 预览行的展示分类。
#[must_use]
pub fn classify_diff_line(line: &str) -> DiffLineKind {
    if line.starts_with('+') && !line.starts_with("+++") {
        DiffLineKind::Added
    } else if line.starts_with('-') && !line.starts_with("---") {
        DiffLineKind::Removed
    } else if line.starts_with("@@") {
        DiffLineKind::Hunk
    } else {
        DiffLineKind::Context
    }
}

/// 权限选项的统一中文标签（CLI 与 TUI 单一事实来源）。
#[must_use]
pub const fn permission_option_label(opt: PromptOption) -> &'static str {
    match opt {
        PromptOption::AllowOnce => "允许一次",
        PromptOption::AllowAlways => "始终允许",
        PromptOption::DenyOnce => "拒绝一次",
        PromptOption::DenyAlways => "始终拒绝",
    }
}

/// 按权限提示实际提供的 `options` 生成一致的按键提示文案。
#[must_use]
pub fn permission_shortcuts_hint(options: &[PromptOption]) -> &'static str {
    let allow_always = options.contains(&PromptOption::AllowAlways);
    let deny_always = options.contains(&PromptOption::DenyAlways);
    match (allow_always, deny_always) {
        (true, true) => "[y]允许 / [a]始终允许 / [n]拒绝 / [N]始终拒绝",
        (true, false) => "[y]允许 / [a]始终允许 / [n/N]拒绝",
        (false, _) => "[y]允许 / [n]拒绝",
    }
}

/// 权限风险等级的统一短标签。
#[must_use]
pub const fn permission_risk_label(risk: Risk) -> &'static str {
    match risk {
        Risk::Low => "Low",
        Risk::Medium => "Medium",
        Risk::High => "High",
    }
}

/// 统一格式化 `/status` 会话状态摘要（CLI REPL 与 TUI 共用）。
#[must_use]
pub fn format_session_status(
    model: &str,
    workdir: &str,
    mode: PermissionMode,
    phase: &str,
    cost_usd: f64,
    cache_hit_pct: f64,
    session_id: &str,
) -> String {
    format!(
        "模型: {model} | 工作目录: {workdir} | 权限模式: {mode:?} | 阶段: {phase} | 成本: ${cost_usd:.4} (Cache {cache_hit_pct:.1}%) | 会话: {session_id}"
    )
}

/// 统一格式化 `/tokens` 上下文与会话 Token 计量（CLI REPL 与 TUI 共用）。
#[must_use]
pub fn format_tokens_summary(
    message_count: usize,
    ctx_tokens: usize,
    session_output_tokens: Option<usize>,
    turn_count: Option<usize>,
) -> String {
    match (session_output_tokens, turn_count) {
        (Some(out_toks), Some(turns)) if turns > 0 => format!(
            "消息 {message_count} 条 | 上下文 ~{ctx_tokens} tokens | 会话输出累计 {out_toks}（均 {}/turn，共 {turns} turn）",
            out_toks / turns
        ),
        _ => format!(
            "消息 {message_count} 条 / 上下文 ~{ctx_tokens} tokens（压缩触发阈值由上下文预算决定）"
        ),
    }
}

/// 过滤空行、相邻去重并裁剪至最新 `limit` 条。
#[must_use]
pub fn normalize_history_lines<I>(lines: I, limit: usize) -> Vec<String>
where
    I: IntoIterator<Item = String>,
{
    if limit == 0 {
        return Vec::new();
    }
    let mut out: Vec<String> =
        lines
            .into_iter()
            .filter(|s| !s.trim().is_empty())
            .fold(Vec::new(), |mut acc, s| {
                if acc.last().is_none_or(|prev| prev != &s) {
                    acc.push(s);
                }
                acc
            });
    if out.len() > limit {
        let overflow = out.len() - limit;
        out.drain(..overflow);
    }
    out
}

/// 输入历史文件最大读取字节数（256 KiB，拒绝符号链接并防异常大文件 OOM，C-03/C-07）。
const MAX_INPUT_HISTORY_BYTES: usize = 256 * 1024;

/// 从私有文本文件读取行分隔输入历史（自动过滤空行、相邻去重并保留最新 `limit` 条；拒绝符号链接并有界读取）。
#[must_use]
pub fn load_input_history(path: &Utf8Path, limit: usize) -> Vec<String> {
    if limit == 0 {
        return Vec::new();
    }
    let std_path = path.as_std_path();
    let Ok(meta) = std::fs::symlink_metadata(std_path) else {
        return Vec::new();
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Vec::new();
    }
    let Ok(raw) = crate::util::read_file_bounded_utf8(std_path, MAX_INPUT_HISTORY_BYTES) else {
        return Vec::new();
    };
    normalize_history_lines(raw.lines().map(ToOwned::to_owned), limit)
}

/// 以 `0600` 私有权限覆盖保存最新 `limit` 条输入历史（C-04：防止同机其他用户读取提示词历史；拒绝覆写符号链接）。
///
/// # Errors
/// 目标为符号链接、父目录创建失败或文件写入失败时返回 `io::Error`。
pub fn save_input_history(path: &Utf8Path, history: &[String], limit: usize) -> io::Result<()> {
    if history.is_empty() || limit == 0 {
        return Ok(());
    }
    if std::fs::symlink_metadata(path.as_std_path()).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to overwrite symlink history file: {path}"),
        ));
    }
    if let Some(parent) = path.parent()
        && !parent.as_str().is_empty()
    {
        paths::ensure_private_dir(parent)?;
    }
    let start = history.len().saturating_sub(limit);
    let mut content = history[start..].join("\n");
    content.push('\n');
    write_private(path.as_std_path(), content.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use camino::Utf8PathBuf;

    #[test]
    fn diff_line_classification_handles_headers_and_body() {
        assert_eq!(classify_diff_line("+added"), DiffLineKind::Added);
        assert_eq!(classify_diff_line("+++ b/file"), DiffLineKind::Context);
        assert_eq!(classify_diff_line("-removed"), DiffLineKind::Removed);
        assert_eq!(classify_diff_line("--- a/file"), DiffLineKind::Context);
        assert_eq!(classify_diff_line("@@ -1,2 +1,3 @@"), DiffLineKind::Hunk);
        assert_eq!(classify_diff_line(" unchanged"), DiffLineKind::Context);
    }

    #[test]
    fn history_roundtrip_dedups_and_caps() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = Utf8PathBuf::from_path_buf(tmp.path().join("hist.txt")).expect("utf8");
        let raw = vec![
            String::new(),
            "first".to_string(),
            "first".to_string(),
            "second".to_string(),
            "third".to_string(),
        ];
        let normalized = normalize_history_lines(raw, 2);
        assert_eq!(normalized, vec!["second".to_string(), "third".to_string()]);
        save_input_history(&path, &normalized, 2).expect("save");
        let loaded = load_input_history(&path, 2);
        assert_eq!(loaded, normalized);
    }

    #[test]
    fn permission_and_status_formatters_work() {
        assert_eq!(permission_option_label(PromptOption::AllowOnce), "允许一次");
        assert_eq!(permission_risk_label(Risk::High), "High");
        assert_eq!(
            permission_shortcuts_hint(&[
                PromptOption::AllowOnce,
                PromptOption::AllowAlways,
                PromptOption::DenyOnce,
                PromptOption::DenyAlways
            ]),
            "[y]允许 / [a]始终允许 / [n]拒绝 / [N]始终拒绝"
        );
        let st = format_session_status(
            "gpt-4o",
            "/ws",
            PermissionMode::Plan,
            "Idle",
            0.125,
            75.0,
            "sess-1",
        );
        assert!(st.contains("gpt-4o"));
        assert!(st.contains("$0.1250"));
        assert!(st.contains("75.0%"));
        let tok = format_tokens_summary(4, 1200, Some(300), Some(3));
        assert!(tok.contains("均 100/turn"));
    }
}
