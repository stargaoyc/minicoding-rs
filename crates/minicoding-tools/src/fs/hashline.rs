//! Hashline / Checksum 行寻址编辑引擎（RFC-0003 Stage 2）。
//!
//! 解决精确字符串替换（`old_string`）因空格、缩进或重复代码块导致的编辑失败与高输出 token 消耗：
//! - `fs.read(with_hashes=true)` 输出全文件 12 位 SHA-256 checksum 与每行 4 位内容锚点哈希
//!   （`<1-based line>:<4-hex>| <content>`）；
//! - `fs.edit` / `fs.multiedit` 接受 `checksum` + 闭区间 `[start_line, end_line]` + 可选锚点哈希
//!   （`start_hash` / `end_hash`），先校验全文件防过期（`E_STALE_CHECKSUM`）、锚点一致性
//!   （`E_LINE_HASH_MISMATCH`）与区间无重叠（`E_EDIT_CONFLICT`），再按行号降序（bottom-up）
//!   原子替换，保留原始换行风格（LF / CRLF）与末尾换行状态。

use sha2::{Digest, Sha256};
use std::fmt::Write as _;

/// 单条 Hashline 行区间替换指令（1-based 闭区间 `[start_line, end_line]`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HashlineEdit {
    pub start_line: usize,
    pub end_line: usize,
    pub new_string: String,
    pub start_hash: Option<String>,
    pub end_hash: Option<String>,
}

/// Hashline 校验与应用错误（携带机器可读错误码前缀，便于模型自动纠错）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HashlineError {
    #[error(
        "E_STALE_CHECKSUM: file changed on disk (expected `{expected}`, actual `{actual}`); re-read with with_hashes=true"
    )]
    StaleChecksum { expected: String, actual: String },
    #[error(
        "E_LINE_OUT_OF_RANGE: invalid range [{start_line}, {end_line}] for file with {total_lines} lines"
    )]
    LineOutOfRange {
        start_line: usize,
        end_line: usize,
        total_lines: usize,
    },
    #[error(
        "E_LINE_HASH_MISMATCH: line {line} hash mismatch (expected `{expected}`, actual `{actual}`); re-read file"
    )]
    LineHashMismatch {
        line: usize,
        expected: String,
        actual: String,
    },
    #[error(
        "E_EDIT_CONFLICT: overlapping line ranges [{first_start}, {first_end}] and [{second_start}, {second_end}]"
    )]
    EditConflict {
        first_start: usize,
        first_end: usize,
        second_start: usize,
        second_end: usize,
    },
    #[error("E_EMPTY_EDITS: at least one edit range is required")]
    EmptyEdits,
}

/// 计算全文件 12 位 hex SHA-256 校验和。
#[must_use]
pub fn file_checksum(content: &str) -> String {
    let digest = Sha256::digest(content.as_bytes());
    let mut hex = String::with_capacity(12);
    for byte in &digest[..6] {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// 计算单行 4 位 hex SHA-256 锚点哈希（忽略行尾 `\r`）。
#[must_use]
pub fn line_hash(line: &str) -> String {
    let normalized = line.strip_suffix('\r').unwrap_or(line);
    let digest = Sha256::digest(normalized.as_bytes());
    format!("{:02x}{:02x}", digest[0], digest[1])
}

/// 渲染带文件 checksum 头与每行短哈希的 Hashline 视图。
///
/// `offset` 为 0-based 起始行索引，`limit` 为最大输出行数。
#[must_use]
pub fn format_hashline_view(content: &str, offset: usize, limit: usize) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let total_lines = lines.len();
    let cs = file_checksum(content);
    let mut out = format!("# checksum:{cs} total_lines:{total_lines}");
    for (idx, line) in lines.iter().enumerate().skip(offset).take(limit) {
        let line_no = idx + 1;
        let hash = line_hash(line);
        let _ = write!(out, "\n{line_no}:{hash}| {line}");
    }
    out
}

/// 校验 checksum、锚点哈希与区间冲突后，按行号降序（bottom-up）原子应用全部替换。
///
/// # Errors
/// 文件被外部修改、行号越界、行锚点哈希失配或区间重叠时返回 [`HashlineError`]。
pub fn apply_hashline_edits(
    content: &str,
    expected_checksum: &str,
    edits: &[HashlineEdit],
) -> Result<String, HashlineError> {
    if edits.is_empty() {
        return Err(HashlineError::EmptyEdits);
    }

    let actual_checksum = file_checksum(content);
    if !actual_checksum.eq_ignore_ascii_case(expected_checksum.trim()) {
        return Err(HashlineError::StaleChecksum {
            expected: expected_checksum.to_string(),
            actual: actual_checksum,
        });
    }

    let line_ending = if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let had_trailing_newline = content.ends_with('\n');
    let mut lines: Vec<String> = content
        .lines()
        .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
        .collect();
    let total_lines = lines.len();

    // 校验每条编辑的范围与可选行锚点哈希
    for edit in edits {
        if edit.start_line == 0 || edit.end_line < edit.start_line || edit.end_line > total_lines {
            return Err(HashlineError::LineOutOfRange {
                start_line: edit.start_line,
                end_line: edit.end_line,
                total_lines,
            });
        }
        if let Some(ref exp) = edit.start_hash {
            let actual = line_hash(&lines[edit.start_line - 1]);
            if !actual.eq_ignore_ascii_case(exp.trim()) {
                return Err(HashlineError::LineHashMismatch {
                    line: edit.start_line,
                    expected: exp.clone(),
                    actual,
                });
            }
        }
        if let Some(ref exp) = edit.end_hash {
            let actual = line_hash(&lines[edit.end_line - 1]);
            if !actual.eq_ignore_ascii_case(exp.trim()) {
                return Err(HashlineError::LineHashMismatch {
                    line: edit.end_line,
                    expected: exp.clone(),
                    actual,
                });
            }
        }
    }

    // 排序并检测重叠区间
    let mut ordered: Vec<&HashlineEdit> = edits.iter().collect();
    ordered.sort_by_key(|e| (e.start_line, e.end_line));
    for pair in ordered.windows(2) {
        if pair[0].end_line >= pair[1].start_line {
            return Err(HashlineError::EditConflict {
                first_start: pair[0].start_line,
                first_end: pair[0].end_line,
                second_start: pair[1].start_line,
                second_end: pair[1].end_line,
            });
        }
    }

    // 从大行号向小行号（bottom-up）应用替换，避免上方行号漂移。
    // 若非空 `new_string` 末尾带单个换行（LLM 常见输出形态），先剥离这一个尾换行再分行，
    // 防止在替换块后凭空注入多余空行（单个 `"\n"` 仍按一个空行处理；`"\n\n"` 保留显式空行）。
    for edit in ordered.into_iter().rev() {
        let replacement: Vec<String> = if edit.new_string.is_empty() {
            Vec::new()
        } else {
            let trimmed_eol = edit
                .new_string
                .strip_suffix("\r\n")
                .or_else(|| edit.new_string.strip_suffix('\n'))
                .unwrap_or(&edit.new_string);
            trimmed_eol
                .split('\n')
                .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
                .collect()
        };
        let range = (edit.start_line - 1)..edit.end_line;
        lines.splice(range, replacement);
    }

    let mut rebuilt = lines.join(line_ending);
    if had_trailing_newline && !rebuilt.is_empty() {
        rebuilt.push_str(line_ending);
    }
    Ok(rebuilt)
}

/// 将 [`HashlineError`] 格式化为自带最新 Hashline 切片的可执行修复指引（Error-as-Fix-Instruction）。
///
/// 当发生 `StaleChecksum` / `LineHashMismatch` / `LineOutOfRange` 时，直接在错误消息末尾回附
/// 目标行附近最多 15 行的最新 `checksum` + `line:hash|` 锚点，使模型无需额外再调一轮 `fs.read` 即可立即自修。
#[must_use]
pub fn format_actionable_hashline_error(
    content: &str,
    err: &HashlineError,
    hint_line: Option<usize>,
) -> String {
    let focus_line = match err {
        HashlineError::LineHashMismatch { line, .. } => Some(*line),
        HashlineError::StaleChecksum { .. } | HashlineError::LineOutOfRange { .. } => hint_line,
        HashlineError::EditConflict { .. } | HashlineError::EmptyEdits => None,
    };
    let Some(center) = focus_line else {
        return err.to_string();
    };
    let total_lines = content.lines().count();
    if total_lines == 0 {
        return err.to_string();
    }
    let clamped = center.clamp(1, total_lines);
    let offset = clamped.saturating_sub(6); // 0-based: 5 lines of context before
    let snippet = format_hashline_view(content, offset, 15);
    format!(
        "{err}\n\nCurrent Hashline slice around line {clamped} (use these updated anchors directly):\n{snippet}"
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::pedantic)]
    use super::*;

    #[test]
    fn format_view_includes_checksum_and_line_hashes() {
        let content = "fn a() {}\nfn b() {}\nfn c() {}\n";
        let view = format_hashline_view(content, 0, 10);
        let cs = file_checksum(content);
        assert!(view.starts_with(&format!("# checksum:{cs} total_lines:3")));
        let h2 = line_hash("fn b() {}");
        assert!(view.contains(&format!("\n2:{h2}| fn b() {{}}")));
    }

    #[test]
    fn apply_multiple_non_overlapping_edits_bottom_up() {
        let content = "line1\nline2\nline3\nline4\nline5\n";
        let cs = file_checksum(content);
        let edits = vec![
            HashlineEdit {
                start_line: 1,
                end_line: 2,
                new_string: "FIRST\nSECOND\nEXTRA".into(),
                start_hash: Some(line_hash("line1")),
                end_hash: Some(line_hash("line2")),
            },
            HashlineEdit {
                start_line: 4,
                end_line: 5,
                new_string: "LAST".into(),
                start_hash: Some(line_hash("line4")),
                end_hash: None,
            },
        ];
        let updated = apply_hashline_edits(content, &cs, &edits).expect("apply ok");
        assert_eq!(updated, "FIRST\nSECOND\nEXTRA\nline3\nLAST\n");
    }

    #[test]
    fn rejects_stale_checksum_line_hash_mismatch_and_overlap() {
        let content = "a\nb\nc\nd\n";
        let cs = file_checksum(content);

        let err = apply_hashline_edits(
            content,
            "000000000000",
            &[HashlineEdit {
                start_line: 1,
                end_line: 1,
                new_string: "x".into(),
                start_hash: None,
                end_hash: None,
            }],
        )
        .unwrap_err();
        assert!(matches!(err, HashlineError::StaleChecksum { .. }));

        let err2 = apply_hashline_edits(
            content,
            &cs,
            &[HashlineEdit {
                start_line: 2,
                end_line: 2,
                new_string: "x".into(),
                start_hash: Some("ffff".into()),
                end_hash: None,
            }],
        )
        .unwrap_err();
        assert!(matches!(
            err2,
            HashlineError::LineHashMismatch { line: 2, .. }
        ));
        let actionable = format_actionable_hashline_error(content, &err2, Some(2));
        assert!(actionable.contains(&format!("# checksum:{cs}")));
        assert!(actionable.contains(&format!("2:{}| b", line_hash("b"))));

        let err3 = apply_hashline_edits(
            content,
            &cs,
            &[
                HashlineEdit {
                    start_line: 1,
                    end_line: 3,
                    new_string: "x".into(),
                    start_hash: None,
                    end_hash: None,
                },
                HashlineEdit {
                    start_line: 3,
                    end_line: 4,
                    new_string: "y".into(),
                    start_hash: None,
                    end_hash: None,
                },
            ],
        )
        .unwrap_err();
        assert!(matches!(err3, HashlineError::EditConflict { .. }));
    }

    #[test]
    fn trailing_newline_in_new_string_does_not_inject_spurious_blank_line() {
        let content = "let a = 1;\nlet b = 2;\n";
        let cs = file_checksum(content);
        let updated = apply_hashline_edits(
            content,
            &cs,
            &[HashlineEdit {
                start_line: 1,
                end_line: 1,
                new_string: "let a = 42;\n".into(),
                start_hash: Some(line_hash("let a = 1;")),
                end_hash: None,
            }],
        )
        .expect("apply ok");
        assert_eq!(updated, "let a = 42;\nlet b = 2;\n");
    }
}
