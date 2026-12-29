//! Zero-dependency recursive-descent POSIX/Bash AST parser with bounded nesting depth.

use super::ast::{
    AndOrList, AndOrOp, CommandNode, CompoundKind, ListItem, MAX_AST_DEPTH, ParseError, Pipeline,
    Program, Redirect, SimpleCommand, Word,
};
use super::lexer::{LexWord, Token, tokenize};

/// Parse shell command text into a strongly-typed [`Program`] AST.
pub(crate) fn parse_program(src: &str) -> Result<Program, ParseError> {
    parse_program_depth(src, 0)
}

fn parse_program_depth(src: &str, depth: usize) -> Result<Program, ParseError> {
    if depth > MAX_AST_DEPTH {
        return Err(ParseError::MaxDepthExceeded);
    }
    let tokens = tokenize(src)?;
    let mut parser = Parser {
        tokens,
        pos: 0,
        depth,
    };
    let program = parser.parse_list(&[])?;
    parser.skip_newlines();
    if let Some(tok) = parser.peek() {
        return Err(ParseError::UnexpectedToken(format!("{tok:?}")));
    }
    Ok(program)
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    depth: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn peek_at(&self, offset: usize) -> Option<&Token> {
        self.tokens.get(self.pos + offset)
    }

    fn next(&mut self) -> Option<Token> {
        if self.pos < self.tokens.len() {
            let tok = self.tokens[self.pos].clone();
            self.pos += 1;
            Some(tok)
        } else {
            None
        }
    }

    fn skip_newlines(&mut self) {
        while matches!(self.peek(), Some(Token::Newline)) {
            self.pos += 1;
        }
    }

    fn peek_word_str(&self) -> Option<&str> {
        match self.peek() {
            Some(Token::Word(w)) if !w.was_quoted => Some(w.unquoted.as_str()),
            _ => None,
        }
    }

    fn is_stop_token(&self, stop_words: &[&str]) -> bool {
        match self.peek() {
            None | Some(Token::RParen | Token::DoubleSemi) => true,
            Some(Token::Word(w)) if !w.was_quoted => stop_words.contains(&w.unquoted.as_str()),
            _ => false,
        }
    }

    fn build_word(&self, lw: LexWord) -> Result<Word, ParseError> {
        let mut substitutions = Vec::with_capacity(lw.sub_sources.len());
        for src in lw.sub_sources {
            substitutions.push(parse_program_depth(&src, self.depth + 1)?);
        }
        let mut process_subs = Vec::with_capacity(lw.proc_sub_sources.len());
        for (dir, src) in lw.proc_sub_sources {
            process_subs.push((dir, parse_program_depth(&src, self.depth + 1)?));
        }
        Ok(Word {
            raw: lw.raw,
            unquoted: lw.unquoted,
            has_dynamic_expansion: lw.has_dynamic_expansion,
            substitutions,
            process_subs,
        })
    }

    fn parse_list(&mut self, stop_words: &[&str]) -> Result<Program, ParseError> {
        let mut statements = Vec::new();
        loop {
            self.skip_newlines();
            if self.is_stop_token(stop_words) {
                break;
            }
            if matches!(self.peek(), Some(Token::Semi)) {
                self.pos += 1;
                continue;
            }
            let and_or = self.parse_and_or()?;
            match self.peek() {
                Some(Token::Amp) => {
                    self.pos += 1;
                    statements.push(ListItem::Background(and_or));
                }
                Some(Token::Semi | Token::Newline) => {
                    self.pos += 1;
                    statements.push(ListItem::AndOr(and_or));
                }
                _ => {
                    statements.push(ListItem::AndOr(and_or));
                    break;
                }
            }
        }
        Ok(Program { statements })
    }

    fn parse_and_or(&mut self) -> Result<AndOrList, ParseError> {
        let first = self.parse_pipeline()?;
        let mut rest = Vec::new();
        loop {
            let op = match self.peek() {
                Some(Token::AndIf) => AndOrOp::And,
                Some(Token::OrIf) => AndOrOp::Or,
                _ => break,
            };
            self.pos += 1;
            self.skip_newlines();
            let rhs = self.parse_pipeline()?;
            rest.push((op, rhs));
        }
        Ok(AndOrList { first, rest })
    }

    fn parse_pipeline(&mut self) -> Result<Pipeline, ParseError> {
        let mut negated = false;
        if self.peek_word_str() == Some("!") {
            self.pos += 1;
            negated = true;
        }
        let mut commands = vec![self.parse_command()?];
        while matches!(self.peek(), Some(Token::Pipe | Token::PipeAmp)) {
            self.pos += 1;
            self.skip_newlines();
            commands.push(self.parse_command()?);
        }
        Ok(Pipeline { negated, commands })
    }

    fn parse_command(&mut self) -> Result<CommandNode, ParseError> {
        if self.depth > MAX_AST_DEPTH {
            return Err(ParseError::MaxDepthExceeded);
        }
        match self.peek() {
            Some(Token::LParen) => self.parse_subshell(),
            Some(Token::Word(w)) if !w.was_quoted => match w.unquoted.as_str() {
                "{" => self.parse_brace_group(),
                "function" => self.parse_function_keyword(),
                "if" => self.parse_if(),
                "for" => self.parse_for(),
                "while" => self.parse_loop(CompoundKind::While),
                "until" => self.parse_loop(CompoundKind::Until),
                "case" => self.parse_case(),
                _ => {
                    if matches!(self.peek_at(1), Some(Token::LParen))
                        && matches!(self.peek_at(2), Some(Token::RParen))
                    {
                        self.parse_posix_function()
                    } else {
                        self.parse_simple_command()
                    }
                }
            },
            _ => self.parse_simple_command(),
        }
    }

    fn parse_subshell(&mut self) -> Result<CommandNode, ParseError> {
        self.pos += 1; // consume '('
        self.depth += 1;
        let prog = self.parse_list(&[])?;
        self.depth -= 1;
        self.skip_newlines();
        if !matches!(self.next(), Some(Token::RParen)) {
            return Err(ParseError::UnterminatedGroup);
        }
        Ok(CommandNode::Subshell(prog))
    }

    fn parse_brace_group(&mut self) -> Result<CommandNode, ParseError> {
        self.pos += 1; // consume '{'
        self.depth += 1;
        let prog = self.parse_list(&["}"])?;
        self.depth -= 1;
        self.skip_newlines();
        if self.peek_word_str() != Some("}") {
            return Err(ParseError::UnterminatedGroup);
        }
        self.pos += 1;
        Ok(CommandNode::BraceGroup(prog))
    }

    fn parse_posix_function(&mut self) -> Result<CommandNode, ParseError> {
        let Some(Token::Word(name_w)) = self.next() else {
            return Err(ParseError::UnexpectedToken("function name".into()));
        };
        self.pos += 2; // consume '(' and ')'
        self.skip_newlines();
        self.depth += 1;
        let body = self.parse_command()?;
        self.depth -= 1;
        Ok(CommandNode::FunctionDef {
            name: name_w.unquoted,
            body: Box::new(body),
        })
    }

    fn parse_function_keyword(&mut self) -> Result<CommandNode, ParseError> {
        self.pos += 1; // consume 'function'
        let Some(Token::Word(name_w)) = self.next() else {
            return Err(ParseError::UnexpectedToken("function name".into()));
        };
        if matches!(self.peek(), Some(Token::LParen))
            && matches!(self.peek_at(1), Some(Token::RParen))
        {
            self.pos += 2;
        }
        self.skip_newlines();
        self.depth += 1;
        let body = self.parse_command()?;
        self.depth -= 1;
        Ok(CommandNode::FunctionDef {
            name: name_w.unquoted,
            body: Box::new(body),
        })
    }

    fn parse_if(&mut self) -> Result<CommandNode, ParseError> {
        self.pos += 1; // consume 'if'
        self.depth += 1;
        let mut body = Vec::new();
        loop {
            let cond = self.parse_list(&["then"])?;
            body.push(cond);
            if self.peek_word_str() != Some("then") {
                self.depth -= 1;
                return Err(ParseError::UnterminatedGroup);
            }
            self.pos += 1;
            let branch = self.parse_list(&["elif", "else", "fi"])?;
            body.push(branch);
            match self.peek_word_str() {
                Some("elif") => {
                    self.pos += 1;
                }
                Some("else") => {
                    self.pos += 1;
                    let else_branch = self.parse_list(&["fi"])?;
                    body.push(else_branch);
                    if self.peek_word_str() != Some("fi") {
                        self.depth -= 1;
                        return Err(ParseError::UnterminatedGroup);
                    }
                    self.pos += 1;
                    break;
                }
                Some("fi") => {
                    self.pos += 1;
                    break;
                }
                _ => {
                    self.depth -= 1;
                    return Err(ParseError::UnterminatedGroup);
                }
            }
        }
        self.depth -= 1;
        let redirects = self.parse_trailing_redirects()?;
        Ok(CommandNode::Compound {
            kind: CompoundKind::If,
            body,
            redirects,
        })
    }

    fn parse_for(&mut self) -> Result<CommandNode, ParseError> {
        self.pos += 1; // consume 'for'
        self.depth += 1;
        let mut body = Vec::new();
        // Skip header words (e.g. `f in $(ls)`) while preserving any command substitutions inside header words!
        let mut header_words = Vec::new();
        while let Some(tok) = self.peek() {
            match tok {
                Token::Semi | Token::Newline => {
                    self.pos += 1;
                    if self.peek_word_str() == Some("do") {
                        break;
                    }
                }
                Token::Word(w) if !w.was_quoted && w.unquoted == "do" => break,
                Token::Word(_) => {
                    if let Some(Token::Word(lw)) = self.next() {
                        header_words.push(self.build_word(lw)?);
                    }
                }
                _ => break,
            }
        }
        if !header_words.is_empty() {
            body.push(Program {
                statements: vec![ListItem::AndOr(AndOrList {
                    first: Pipeline {
                        negated: false,
                        commands: vec![CommandNode::Simple(SimpleCommand {
                            assignments: Vec::new(),
                            words: header_words,
                            redirects: Vec::new(),
                        })],
                    },
                    rest: Vec::new(),
                })],
            });
        }
        self.skip_newlines();
        if self.peek_word_str() != Some("do") {
            self.depth -= 1;
            return Err(ParseError::UnterminatedGroup);
        }
        self.pos += 1;
        let loop_body = self.parse_list(&["done"])?;
        body.push(loop_body);
        if self.peek_word_str() != Some("done") {
            self.depth -= 1;
            return Err(ParseError::UnterminatedGroup);
        }
        self.pos += 1;
        self.depth -= 1;
        let redirects = self.parse_trailing_redirects()?;
        Ok(CommandNode::Compound {
            kind: CompoundKind::For,
            body,
            redirects,
        })
    }

    fn parse_loop(&mut self, kind: CompoundKind) -> Result<CommandNode, ParseError> {
        self.pos += 1; // consume 'while' / 'until'
        self.depth += 1;
        let cond = self.parse_list(&["do"])?;
        if self.peek_word_str() != Some("do") {
            self.depth -= 1;
            return Err(ParseError::UnterminatedGroup);
        }
        self.pos += 1;
        let loop_body = self.parse_list(&["done"])?;
        if self.peek_word_str() != Some("done") {
            self.depth -= 1;
            return Err(ParseError::UnterminatedGroup);
        }
        self.pos += 1;
        self.depth -= 1;
        let redirects = self.parse_trailing_redirects()?;
        Ok(CommandNode::Compound {
            kind,
            body: vec![cond, loop_body],
            redirects,
        })
    }

    fn parse_case(&mut self) -> Result<CommandNode, ParseError> {
        self.pos += 1; // consume 'case'
        self.depth += 1;
        let mut body = Vec::new();
        // Subject word (preserve any substitutions)
        if let Some(Token::Word(lw)) = self.next() {
            let w = self.build_word(lw)?;
            body.push(Program {
                statements: vec![ListItem::AndOr(AndOrList {
                    first: Pipeline {
                        negated: false,
                        commands: vec![CommandNode::Simple(SimpleCommand {
                            assignments: Vec::new(),
                            words: vec![w],
                            redirects: Vec::new(),
                        })],
                    },
                    rest: Vec::new(),
                })],
            });
        }
        self.skip_newlines();
        if self.peek_word_str() == Some("in") {
            self.pos += 1;
        }
        loop {
            self.skip_newlines();
            if self.peek_word_str() == Some("esac") {
                self.pos += 1;
                break;
            }
            if self.peek().is_none() {
                self.depth -= 1;
                return Err(ParseError::UnterminatedGroup);
            }
            // Optional leading '(' before pattern
            if matches!(self.peek(), Some(Token::LParen)) {
                self.pos += 1;
            }
            // Consume pattern list until ')', preserving any embedded command/process substitutions
            // so `case x in $(rm -rf /)) ... esac` cannot bypass the L0 Shell AST analyzer.
            let mut pattern_words = Vec::new();
            while let Some(tok) = self.next() {
                match tok {
                    Token::RParen => break,
                    Token::Word(lw) => {
                        let w = self.build_word(lw)?;
                        if !w.substitutions.is_empty() || !w.process_subs.is_empty() {
                            pattern_words.push(w);
                        }
                    }
                    _ => {}
                }
            }
            if !pattern_words.is_empty() {
                body.push(Program {
                    statements: vec![ListItem::AndOr(AndOrList {
                        first: Pipeline {
                            negated: false,
                            commands: vec![CommandNode::Simple(SimpleCommand {
                                assignments: Vec::new(),
                                words: pattern_words,
                                redirects: Vec::new(),
                            })],
                        },
                        rest: Vec::new(),
                    })],
                });
            }
            let arm = self.parse_list(&["esac"])?;
            body.push(arm);
            if matches!(self.peek(), Some(Token::DoubleSemi)) {
                self.pos += 1;
            }
        }
        self.depth -= 1;
        let redirects = self.parse_trailing_redirects()?;
        Ok(CommandNode::Compound {
            kind: CompoundKind::Case,
            body,
            redirects,
        })
    }

    fn parse_trailing_redirects(&mut self) -> Result<Vec<Redirect>, ParseError> {
        let mut redirects = Vec::new();
        while let Some(Token::Redirect(fd, op)) = self.peek().copied_redirect() {
            self.pos += 1;
            let Some(Token::Word(target_lw)) = self.next() else {
                return Err(ParseError::UnexpectedToken("redirect target".into()));
            };
            redirects.push(Redirect {
                fd,
                op,
                target: self.build_word(target_lw)?,
            });
        }
        Ok(redirects)
    }

    fn parse_simple_command(&mut self) -> Result<CommandNode, ParseError> {
        let mut assignments = Vec::new();
        let mut words = Vec::new();
        let mut redirects = Vec::new();

        loop {
            match self.peek() {
                Some(Token::Redirect(fd, op)) => {
                    let (fd, op) = (*fd, *op);
                    self.pos += 1;
                    let Some(Token::Word(target_lw)) = self.next() else {
                        return Err(ParseError::UnexpectedToken("redirect target".into()));
                    };
                    redirects.push(Redirect {
                        fd,
                        op,
                        target: self.build_word(target_lw)?,
                    });
                }
                Some(Token::Word(w)) if !w.was_quoted && w.unquoted == "}" => break,
                Some(Token::Word(_)) => {
                    let Some(Token::Word(lw)) = self.next() else {
                        break;
                    };
                    if words.is_empty()
                        && let Some((name, val_str)) = split_leading_assignment(&lw)
                    {
                        let mut val_lw = lw;
                        val_lw.unquoted = val_str;
                        assignments.push((name, self.build_word(val_lw)?));
                    } else {
                        words.push(self.build_word(lw)?);
                    }
                }
                _ => break,
            }
        }

        if assignments.is_empty() && words.is_empty() && redirects.is_empty() {
            return Err(ParseError::UnexpectedToken(format!("{:?}", self.peek())));
        }

        Ok(CommandNode::Simple(SimpleCommand {
            assignments,
            words,
            redirects,
        }))
    }
}

trait RedirectPeek {
    fn copied_redirect(&self) -> Option<Token>;
}

impl RedirectPeek for Option<&Token> {
    fn copied_redirect(&self) -> Option<Token> {
        match self {
            Some(Token::Redirect(fd, op)) => Some(Token::Redirect(*fd, *op)),
            _ => None,
        }
    }
}

/// Split a leading unquoted `NAME=VALUE` assignment when `NAME` is a valid POSIX identifier.
fn split_leading_assignment(lw: &LexWord) -> Option<(String, String)> {
    let eq = lw.raw.find('=')?;
    let name = &lw.raw[..eq];
    if name.is_empty() {
        return None;
    }
    let mut chars = name.chars();
    let first = chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    let val = lw
        .unquoted
        .split_once('=')
        .map_or_else(String::new, |(_, v)| v.to_string());
    Some((name.to_string(), val))
}
