//! State-machine POSIX/Bash lexer supporting quoting, ANSI-C escapes, fd redirects,
//! nested command substitutions (`$(...)` and backticks), and process substitutions (`<(...)`).

use super::ast::{ParseError, ProcSubDir, RedirectOp};

/// Lexed word carrying raw text, unquoted literal value, and nested raw sub-programs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LexWord {
    pub(crate) raw: String,
    pub(crate) unquoted: String,
    pub(crate) has_dynamic_expansion: bool,
    pub(crate) sub_sources: Vec<String>,
    pub(crate) proc_sub_sources: Vec<(ProcSubDir, String)>,
    pub(crate) was_quoted: bool,
}

/// Token stream element produced by [`tokenize`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Token {
    Word(LexWord),
    Semi,
    DoubleSemi,
    Amp,
    AndIf,
    Pipe,
    PipeAmp,
    OrIf,
    Newline,
    LParen,
    RParen,
    Redirect(Option<u32>, RedirectOp),
}

struct Lexer {
    chars: Vec<char>,
    pos: usize,
}

impl Lexer {
    fn new(src: &str) -> Self {
        Self {
            chars: src.chars().collect(),
            pos: 0,
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<char> {
        self.chars.get(self.pos + offset).copied()
    }

    fn next(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += 1;
        Some(ch)
    }

    fn skip_horizontal_ws(&mut self) {
        while let Some(c) = self.peek() {
            if c == ' ' || c == '\t' {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn skip_comment(&mut self) {
        while let Some(c) = self.peek() {
            if c == '\n' || c == '\r' {
                break;
            }
            self.pos += 1;
        }
    }

    /// Parse a balanced `(...)` body starting right after the opening `(`.
    fn read_balanced_parens(&mut self) -> Result<String, ParseError> {
        let mut out = String::new();
        let mut depth = 1usize;
        let mut in_single = false;
        let mut in_double = false;
        while let Some(c) = self.next() {
            if in_single {
                if c == '\'' {
                    in_single = false;
                }
                out.push(c);
                continue;
            }
            if in_double {
                if c == '\\' {
                    out.push(c);
                    if let Some(esc) = self.next() {
                        out.push(esc);
                    }
                    continue;
                }
                if c == '"' {
                    in_double = false;
                }
                out.push(c);
                continue;
            }
            match c {
                '\\' => {
                    out.push(c);
                    if let Some(esc) = self.next() {
                        out.push(esc);
                    }
                }
                '\'' => {
                    in_single = true;
                    out.push(c);
                }
                '"' => {
                    in_double = true;
                    out.push(c);
                }
                '(' => {
                    depth += 1;
                    out.push(c);
                }
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(out);
                    }
                    out.push(c);
                }
                _ => out.push(c),
            }
        }
        Err(ParseError::UnterminatedSubstitution)
    }

    /// Parse a backtick command substitution body starting right after the opening `` ` ``.
    fn read_backtick(&mut self) -> Result<String, ParseError> {
        let mut out = String::new();
        while let Some(c) = self.next() {
            match c {
                '\\' => {
                    if let Some(esc) = self.next() {
                        if matches!(esc, '$' | '`' | '\\') {
                            out.push(esc);
                        } else {
                            out.push('\\');
                            out.push(esc);
                        }
                    } else {
                        return Err(ParseError::UnterminatedSubstitution);
                    }
                }
                '`' => return Ok(out),
                _ => out.push(c),
            }
        }
        Err(ParseError::UnterminatedSubstitution)
    }

    /// Parse ANSI-C `$'...'` starting right after `$'`.
    fn read_ansi_c_quote(&mut self) -> Result<(String, String), ParseError> {
        let mut raw = String::from("$'");
        let mut unquoted = String::new();
        while let Some(c) = self.next() {
            raw.push(c);
            if c == '\'' {
                return Ok((raw, unquoted));
            }
            if c != '\\' {
                unquoted.push(c);
                continue;
            }
            let Some(esc) = self.next() else {
                return Err(ParseError::UnterminatedQuote);
            };
            raw.push(esc);
            match esc {
                'n' => unquoted.push('\n'),
                'r' => unquoted.push('\r'),
                't' => unquoted.push('\t'),
                '\\' => unquoted.push('\\'),
                '\'' => unquoted.push('\''),
                '"' => unquoted.push('"'),
                'a' => unquoted.push('\x07'),
                'b' => unquoted.push('\x08'),
                'e' | 'E' => unquoted.push('\x1b'),
                'f' => unquoted.push('\x0c'),
                'v' => unquoted.push('\x0b'),
                'x' => {
                    let mut hex = String::new();
                    for _ in 0..2 {
                        if let Some(h) = self.peek().filter(char::is_ascii_hexdigit) {
                            self.pos += 1;
                            raw.push(h);
                            hex.push(h);
                        } else {
                            break;
                        }
                    }
                    if let Ok(byte) = u8::from_str_radix(&hex, 16)
                        && byte != 0
                    {
                        unquoted.push(char::from(byte));
                    }
                }
                'u' | 'U' => {
                    let max_digits = if esc == 'u' { 4 } else { 8 };
                    let mut hex = String::new();
                    for _ in 0..max_digits {
                        if let Some(h) = self.peek().filter(char::is_ascii_hexdigit) {
                            self.pos += 1;
                            raw.push(h);
                            hex.push(h);
                        } else {
                            break;
                        }
                    }
                    if let Ok(cp) = u32::from_str_radix(&hex, 16)
                        && let Some(ch) = char::from_u32(cp)
                        && ch != '\0'
                    {
                        unquoted.push(ch);
                    }
                }
                '0'..='7' => {
                    let mut oct = String::from(esc);
                    for _ in 0..2 {
                        if let Some(o) = self.peek().filter(|c| matches!(c, '0'..='7')) {
                            self.pos += 1;
                            raw.push(o);
                            oct.push(o);
                        } else {
                            break;
                        }
                    }
                    if let Ok(val) = u32::from_str_radix(&oct, 8)
                        && let Some(ch) = char::from_u32(val & 0xff)
                        && ch != '\0'
                    {
                        unquoted.push(ch);
                    }
                }
                other => {
                    unquoted.push('\\');
                    unquoted.push(other);
                }
            }
        }
        Err(ParseError::UnterminatedQuote)
    }

    /// Check whether the current position starts with an ASCII fd number immediately followed by `<` or `>`.
    fn try_read_fd_redirect(&mut self) -> Option<Token> {
        let start = self.pos;
        let mut digits = String::new();
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                digits.push(c);
                self.pos += 1;
            } else {
                break;
            }
        }
        if digits.is_empty() {
            return None;
        }
        if matches!(self.peek(), Some('>' | '<'))
            && !(self.peek() == Some('<') && self.peek_at(1) == Some('('))
            && !(self.peek() == Some('>') && self.peek_at(1) == Some('('))
        {
            let fd = digits.parse::<u32>().ok();
            if let Some(op) = self.try_read_redirect_op() {
                return Some(Token::Redirect(fd, op));
            }
        }
        self.pos = start;
        None
    }

    fn try_read_redirect_op(&mut self) -> Option<RedirectOp> {
        match (self.peek(), self.peek_at(1), self.peek_at(2)) {
            (Some('&'), Some('>'), Some('>')) => {
                self.pos += 3;
                Some(RedirectOp::AppendOutErr)
            }
            (Some('&'), Some('>'), _) => {
                self.pos += 2;
                Some(RedirectOp::OutErr)
            }
            (Some('>'), Some('>'), _) => {
                self.pos += 2;
                Some(RedirectOp::Append)
            }
            (Some('>'), Some('|'), _) => {
                self.pos += 2;
                Some(RedirectOp::Clobber)
            }
            (Some('>'), Some('&'), _) => {
                self.pos += 2;
                // Distinguish `2>&1` / `>&-` (fd duplication) from `>& file` (bash out+err write).
                let next = self.peek();
                if next.is_some_and(|c| c.is_ascii_digit() || c == '-') {
                    Some(RedirectOp::DupOut)
                } else {
                    Some(RedirectOp::OutErr)
                }
            }
            (Some('>' | '<'), Some('('), _) => None, // process substitution `>(...)` / `<(...)`
            (Some('>'), _, _) => {
                self.pos += 1;
                Some(RedirectOp::Out)
            }
            (Some('<'), Some('<'), Some('<')) => {
                self.pos += 3;
                Some(RedirectOp::HereStr)
            }
            (Some('<'), Some('<'), Some('-')) => {
                self.pos += 3;
                Some(RedirectOp::HereDoc)
            }
            (Some('<'), Some('<'), _) => {
                self.pos += 2;
                Some(RedirectOp::HereDoc)
            }
            (Some('<'), Some('>'), _) => {
                self.pos += 2;
                Some(RedirectOp::InOut)
            }
            (Some('<'), _, _) => {
                self.pos += 1;
                Some(RedirectOp::In)
            }
            _ => None,
        }
    }

    #[allow(clippy::too_many_lines)]
    fn read_word(&mut self, prev_is_rparen: bool) -> Result<LexWord, ParseError> {
        let mut raw = String::new();
        let mut unquoted = String::new();
        let mut has_dynamic_expansion = false;
        let mut sub_sources = Vec::new();
        let mut proc_sub_sources = Vec::new();
        let mut was_quoted = false;
        let mut has_open_brace_in_word = false;

        // Allow compact function bodies like `:(){:|:&};:` where `{` immediately follows `)`.
        if prev_is_rparen && self.peek() == Some('{') {
            self.pos += 1;
            return Ok(LexWord {
                raw: "{".to_string(),
                unquoted: "{".to_string(),
                has_dynamic_expansion: false,
                sub_sources,
                proc_sub_sources,
                was_quoted: false,
            });
        }

        while let Some(c) = self.peek() {
            match c {
                ' ' | '\t' | '\n' | '\r' | ';' | '|' | '&' | '(' | ')' => break,
                '<' | '>' => {
                    if self.peek_at(1) == Some('(') {
                        let dir = if c == '<' {
                            ProcSubDir::Input
                        } else {
                            ProcSubDir::Output
                        };
                        self.pos += 2;
                        let inner = self.read_balanced_parens()?;
                        raw.push(c);
                        raw.push('(');
                        raw.push_str(&inner);
                        raw.push(')');
                        has_dynamic_expansion = true;
                        proc_sub_sources.push((dir, inner));
                    } else {
                        break;
                    }
                }
                '{' => {
                    has_open_brace_in_word = true;
                    self.pos += 1;
                    raw.push('{');
                    unquoted.push('{');
                    // In compact `{:|:&}`, if `{` is the entire prefix before another char that isn't part of brace expansion,
                    // keep `{` standalone only when followed by operator or whitespace; wait: `{:` in `:(){:|:&};:`
                    // already matched `prev_is_rparen` above.
                }
                '}' => {
                    // Split trailing `}` as a separate token when this word didn't open `{` (e.g. `echo ok}`).
                    if !raw.is_empty() && !has_open_brace_in_word {
                        break;
                    }
                    self.pos += 1;
                    raw.push('}');
                    unquoted.push('}');
                    if raw == "}" {
                        break;
                    }
                }
                '\\' => {
                    self.pos += 1;
                    raw.push('\\');
                    if let Some(esc) = self.next() {
                        raw.push(esc);
                        if esc != '\n' {
                            unquoted.push(esc);
                        }
                    }
                }
                '\'' => {
                    was_quoted = true;
                    self.pos += 1;
                    raw.push('\'');
                    let mut closed = false;
                    while let Some(sc) = self.next() {
                        raw.push(sc);
                        if sc == '\'' {
                            closed = true;
                            break;
                        }
                        unquoted.push(sc);
                    }
                    if !closed {
                        return Err(ParseError::UnterminatedQuote);
                    }
                }
                '"' => {
                    was_quoted = true;
                    self.pos += 1;
                    raw.push('"');
                    self.read_double_quoted(
                        &mut raw,
                        &mut unquoted,
                        &mut has_dynamic_expansion,
                        &mut sub_sources,
                    )?;
                }
                '$' if self.peek_at(1) == Some('\'') => {
                    was_quoted = true;
                    self.pos += 2;
                    let (r, u) = self.read_ansi_c_quote()?;
                    raw.push_str(&r);
                    unquoted.push_str(&u);
                }
                '$' if self.peek_at(1) == Some('"') => {
                    was_quoted = true;
                    self.pos += 2;
                    raw.push_str("$\"");
                    self.read_double_quoted(
                        &mut raw,
                        &mut unquoted,
                        &mut has_dynamic_expansion,
                        &mut sub_sources,
                    )?;
                }
                '$' if self.peek_at(1) == Some('(') => {
                    self.pos += 2;
                    let inner = self.read_balanced_parens()?;
                    raw.push_str("$(");
                    raw.push_str(&inner);
                    raw.push(')');
                    has_dynamic_expansion = true;
                    sub_sources.push(inner);
                }
                '$' => {
                    self.pos += 1;
                    raw.push('$');
                    unquoted.push('$');
                    if let Some(next_c) = self.peek() {
                        if next_c == '{' {
                            has_dynamic_expansion = true;
                            has_open_brace_in_word = true;
                            self.pos += 1;
                            raw.push('{');
                            unquoted.push('{');
                            self.read_brace_expansion(
                                &mut raw,
                                &mut unquoted,
                                &mut has_dynamic_expansion,
                                &mut sub_sources,
                            )?;
                        } else if next_c.is_ascii_alphanumeric()
                            || matches!(next_c, '_' | '@' | '*' | '#' | '?' | '$' | '!' | '-')
                        {
                            has_dynamic_expansion = true;
                        }
                    }
                }
                '`' => {
                    self.pos += 1;
                    let inner = self.read_backtick()?;
                    raw.push('`');
                    raw.push_str(&inner);
                    raw.push('`');
                    has_dynamic_expansion = true;
                    sub_sources.push(inner);
                }
                _ => {
                    self.pos += 1;
                    raw.push(c);
                    unquoted.push(c);
                }
            }
        }

        Ok(LexWord {
            raw,
            unquoted,
            has_dynamic_expansion,
            sub_sources,
            proc_sub_sources,
            was_quoted,
        })
    }

    /// Parse a `${...}` parameter expansion body starting right after `${`,
    /// tracking nested `{...}`, quotes, and extracting embedded `$(...)` / backtick substitutions
    /// so `echo ${x:-$(rm -rf /)}` cannot hide commands from the L0 Shell AST analyzer.
    fn read_brace_expansion(
        &mut self,
        raw: &mut String,
        unquoted: &mut String,
        has_dynamic_expansion: &mut bool,
        sub_sources: &mut Vec<String>,
    ) -> Result<(), ParseError> {
        let mut depth = 1usize;
        while let Some(bc) = self.next() {
            match bc {
                '\\' => {
                    raw.push('\\');
                    if let Some(esc) = self.next() {
                        raw.push(esc);
                        if esc != '\n' {
                            unquoted.push(esc);
                        }
                    } else {
                        return Err(ParseError::UnterminatedSubstitution);
                    }
                }
                '\'' => {
                    raw.push('\'');
                    let mut closed = false;
                    while let Some(sc) = self.next() {
                        raw.push(sc);
                        if sc == '\'' {
                            closed = true;
                            break;
                        }
                        unquoted.push(sc);
                    }
                    if !closed {
                        return Err(ParseError::UnterminatedQuote);
                    }
                }
                '"' => {
                    raw.push('"');
                    self.read_double_quoted(raw, unquoted, has_dynamic_expansion, sub_sources)?;
                }
                '$' if self.peek() == Some('(') => {
                    self.pos += 1;
                    let inner = self.read_balanced_parens()?;
                    raw.push_str("$(");
                    raw.push_str(&inner);
                    raw.push(')');
                    unquoted.push_str("$(");
                    unquoted.push_str(&inner);
                    unquoted.push(')');
                    *has_dynamic_expansion = true;
                    sub_sources.push(inner);
                }
                '`' => {
                    let inner = self.read_backtick()?;
                    raw.push('`');
                    raw.push_str(&inner);
                    raw.push('`');
                    unquoted.push('`');
                    unquoted.push_str(&inner);
                    unquoted.push('`');
                    *has_dynamic_expansion = true;
                    sub_sources.push(inner);
                }
                '{' => {
                    depth += 1;
                    raw.push('{');
                    unquoted.push('{');
                }
                '}' => {
                    depth -= 1;
                    raw.push('}');
                    unquoted.push('}');
                    if depth == 0 {
                        return Ok(());
                    }
                }
                other => {
                    raw.push(other);
                    unquoted.push(other);
                }
            }
        }
        Err(ParseError::UnterminatedSubstitution)
    }

    fn read_double_quoted(
        &mut self,
        raw: &mut String,
        unquoted: &mut String,
        has_dynamic_expansion: &mut bool,
        sub_sources: &mut Vec<String>,
    ) -> Result<(), ParseError> {
        while let Some(c) = self.next() {
            raw.push(c);
            match c {
                '"' => return Ok(()),
                '\\' => {
                    if let Some(esc) = self.next() {
                        raw.push(esc);
                        if matches!(esc, '$' | '`' | '"' | '\\') {
                            unquoted.push(esc);
                        } else if esc != '\n' {
                            unquoted.push('\\');
                            unquoted.push(esc);
                        }
                    } else {
                        return Err(ParseError::UnterminatedQuote);
                    }
                }
                '$' if self.peek() == Some('(') => {
                    self.pos += 1;
                    let inner = self.read_balanced_parens()?;
                    raw.push('(');
                    raw.push_str(&inner);
                    raw.push(')');
                    *has_dynamic_expansion = true;
                    sub_sources.push(inner);
                }
                '$' => {
                    unquoted.push('$');
                    if self.peek().is_some_and(|n| {
                        n == '{'
                            || n.is_ascii_alphanumeric()
                            || matches!(n, '_' | '@' | '*' | '#' | '?' | '$' | '!')
                    }) {
                        *has_dynamic_expansion = true;
                    }
                }
                '`' => {
                    let inner = self.read_backtick()?;
                    raw.push_str(&inner);
                    raw.push('`');
                    *has_dynamic_expansion = true;
                    sub_sources.push(inner);
                }
                _ => unquoted.push(c),
            }
        }
        Err(ParseError::UnterminatedQuote)
    }

    fn lex_all(&mut self) -> Result<Vec<Token>, ParseError> {
        let mut tokens = Vec::new();
        while self.pos < self.chars.len() {
            self.skip_horizontal_ws();
            let Some(c) = self.peek() else {
                break;
            };
            if c == '#' {
                self.skip_comment();
                continue;
            }
            if c == '\r' {
                self.pos += 1;
                if self.peek() == Some('\n') {
                    self.pos += 1;
                }
                tokens.push(Token::Newline);
                continue;
            }
            if c == '\n' {
                self.pos += 1;
                tokens.push(Token::Newline);
                continue;
            }
            if let Some(tok) = self.try_read_fd_redirect() {
                tokens.push(tok);
                continue;
            }
            if let Some(op) = self.try_read_redirect_op() {
                tokens.push(Token::Redirect(None, op));
                continue;
            }
            match (c, self.peek_at(1)) {
                (';', Some(';')) => {
                    self.pos += 2;
                    tokens.push(Token::DoubleSemi);
                }
                (';', _) => {
                    self.pos += 1;
                    tokens.push(Token::Semi);
                }
                ('&', Some('&')) => {
                    self.pos += 2;
                    tokens.push(Token::AndIf);
                }
                ('&', _) => {
                    self.pos += 1;
                    tokens.push(Token::Amp);
                }
                ('|', Some('|')) => {
                    self.pos += 2;
                    tokens.push(Token::OrIf);
                }
                ('|', Some('&')) => {
                    self.pos += 2;
                    tokens.push(Token::PipeAmp);
                }
                ('|', _) => {
                    self.pos += 1;
                    tokens.push(Token::Pipe);
                }
                ('(', _) => {
                    self.pos += 1;
                    tokens.push(Token::LParen);
                }
                (')', _) => {
                    self.pos += 1;
                    tokens.push(Token::RParen);
                }
                _ => {
                    let prev_is_rparen = matches!(tokens.last(), Some(Token::RParen));
                    let word = self.read_word(prev_is_rparen)?;
                    tokens.push(Token::Word(word));
                }
            }
        }
        Ok(tokens)
    }
}

/// 单条 Shell 命令最大解析字节数（128 KiB，防超长命令在同步 AST 词法分析阶段引发 CPU/内存 `DoS`，C-07）。
const MAX_COMMAND_BYTES: usize = 128 * 1024;

/// Tokenize shell source text into structured [`Token`] items.
pub(crate) fn tokenize(src: &str) -> Result<Vec<Token>, ParseError> {
    if src.len() > MAX_COMMAND_BYTES {
        return Err(ParseError::MaxDepthExceeded);
    }
    Lexer::new(src).lex_all()
}
