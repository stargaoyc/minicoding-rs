//! 轻量流式终端 Markdown 与代码语法着色渲染器（零外部新依赖，基于 `anstyle`）。
//!
//! 专为 CLI REPL 的 `Event::Token` 流式输出设计：
//! - 遇到换行立即渲染整行（标题、列表项、围栏代码块语言标头与关键词/字符串/注释着色、行内 `` `code` `` 与 `**bold**`）；
//! - `flush()` 在回合结束或切入工具调用前输出剩余缓冲，绝不吞字。

use anstyle::{AnsiColor, Color, Style};
use std::io::Write;

const HEADING: Style = Style::new()
    .bold()
    .fg_color(Some(Color::Ansi(AnsiColor::Cyan)));
const BOLD: Style = Style::new().bold();
const INLINE_CODE: Style = Style::new().fg_color(Some(Color::Ansi(AnsiColor::Yellow)));
const CODE_BORDER: Style = Style::new()
    .dimmed()
    .fg_color(Some(Color::Ansi(AnsiColor::Cyan)));
const CODE_KW: Style = Style::new().fg_color(Some(Color::Ansi(AnsiColor::Magenta)));
const CODE_STR: Style = Style::new().fg_color(Some(Color::Ansi(AnsiColor::Green)));
const CODE_COMMENT: Style = Style::new().dimmed();
const BULLET: Style = Style::new().fg_color(Some(Color::Ansi(AnsiColor::Cyan)));

/// 流式终端 Markdown 渲染状态机。
pub(super) struct StreamingMarkdownRenderer {
    line_buf: String,
    in_code_block: bool,
    code_lang: String,
}

impl StreamingMarkdownRenderer {
    #[must_use]
    pub(super) fn new() -> Self {
        Self {
            line_buf: String::new(),
            in_code_block: false,
            code_lang: String::new(),
        }
    }

    /// 喂入一段流式文本，逐行渲染并写出到 `out`。
    pub(super) fn push(&mut self, chunk: &str, out: &mut impl Write) {
        for ch in chunk.chars() {
            if ch == '\n' {
                let line = std::mem::take(&mut self.line_buf);
                self.render_line(&line, out);
                let _ = writeln!(out);
            } else {
                self.line_buf.push(ch);
            }
        }
        let _ = out.flush();
    }

    /// 刷出尾部尚未换行的残余缓冲（如流结束、切换至工具调用或思考块）。
    pub(super) fn flush(&mut self, out: &mut impl Write) {
        if !self.line_buf.is_empty() {
            let line = std::mem::take(&mut self.line_buf);
            self.render_line(&line, out);
            let _ = out.flush();
        }
    }

    fn render_line(&mut self, raw_line: &str, out: &mut impl Write) {
        let line = raw_line.trim_end_matches('\r');
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if self.in_code_block {
                self.in_code_block = false;
                self.code_lang.clear();
                let _ = write!(
                    out,
                    "{CODE_BORDER}└────────────────────────────────────{CODE_BORDER:#}"
                );
            } else {
                self.in_code_block = true;
                self.code_lang = rest.trim().to_ascii_lowercase();
                let label = if self.code_lang.is_empty() {
                    "code"
                } else {
                    self.code_lang.as_str()
                };
                let _ = write!(
                    out,
                    "{CODE_BORDER}┌─ {label} ────────────────────────────{CODE_BORDER:#}"
                );
            }
            return;
        }

        if self.in_code_block {
            let _ = write!(out, "{CODE_BORDER}│ {CODE_BORDER:#}");
            render_code_line(line, &self.code_lang, out);
            return;
        }

        if let Some(title) = strip_heading(trimmed) {
            let _ = write!(out, "{HEADING}{title}{HEADING:#}");
            return;
        }

        let indent_len = line.len() - trimmed.len();
        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            let _ = write!(out, "{}{BULLET}•{BULLET:#} ", &line[..indent_len]);
            render_inline_markdown(rest, out);
            return;
        }

        render_inline_markdown(line, out);
    }
}

fn strip_heading(trimmed: &str) -> Option<&str> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        trimmed[hashes..].strip_prefix(' ')
    } else {
        None
    }
}

fn render_inline_markdown(line: &str, out: &mut impl Write) {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'`'
            && let Some(rel_end) = line[i + 1..].find('`')
        {
            let code = &line[i + 1..i + 1 + rel_end];
            let _ = write!(out, "{INLINE_CODE}{code}{INLINE_CODE:#}");
            i += rel_end + 2;
            continue;
        }
        if bytes[i..].starts_with(b"**")
            && let Some(rel_end) = line[i + 2..].find("**")
        {
            let inner = &line[i + 2..i + 2 + rel_end];
            let _ = write!(out, "{BOLD}{inner}{BOLD:#}");
            i += rel_end + 4;
            continue;
        }
        if let Some(ch) = line[i..].chars().next() {
            let _ = write!(out, "{ch}");
            i += ch.len_utf8();
        } else {
            break;
        }
    }
}

fn render_code_line(line: &str, lang: &str, out: &mut impl Write) {
    let hash_comment = matches!(
        lang,
        "py" | "python" | "sh" | "bash" | "zsh" | "toml" | "yaml" | "yml"
    );
    let slash_comment = !hash_comment;
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if (slash_comment && bytes[i..].starts_with(b"//")) || (hash_comment && bytes[i] == b'#') {
            let _ = write!(out, "{CODE_COMMENT}{}{CODE_COMMENT:#}", &line[i..]);
            return;
        }
        if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            let _ = write!(out, "{CODE_STR}{}{CODE_STR:#}", &line[start..i]);
            continue;
        }
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = &line[start..i];
            if is_code_keyword(ident) {
                let _ = write!(out, "{CODE_KW}{ident}{CODE_KW:#}");
            } else {
                let _ = write!(out, "{ident}");
            }
            continue;
        }
        if let Some(ch) = line[i..].chars().next() {
            let _ = write!(out, "{ch}");
            i += ch.len_utf8();
        } else {
            break;
        }
    }
}

fn is_code_keyword(word: &str) -> bool {
    matches!(
        word,
        "fn" | "pub"
            | "let"
            | "mut"
            | "const"
            | "struct"
            | "enum"
            | "impl"
            | "trait"
            | "match"
            | "if"
            | "else"
            | "for"
            | "while"
            | "loop"
            | "return"
            | "async"
            | "await"
            | "use"
            | "mod"
            | "where"
            | "def"
            | "class"
            | "import"
            | "from"
            | "try"
            | "except"
            | "function"
            | "export"
            | "interface"
            | "type"
            | "package"
            | "func"
            | "defer"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_markdown_headings_inline_and_code_blocks_without_dropping_text() {
        let mut r = StreamingMarkdownRenderer::new();
        let mut out = Vec::new();
        r.push(
            "# Title\n- item **bold** and `code`\n```rust\nlet x = \"hi\"; // note\n```\ntail",
            &mut out,
        );
        r.flush(&mut out);
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("Title"));
        assert!(text.contains("bold"));
        assert!(text.contains("code"));
        assert!(text.contains("┌─ rust"));
        assert!(text.contains("let"));
        assert!(text.contains("\"hi\""));
        assert!(text.contains("// note"));
        assert!(text.contains("tail"));
    }
}
