//! Strongly-typed POSIX/Bash subset AST for security policy analysis (RFC-0002 Track A).

/// Maximum allowed nesting depth for subshells, compound commands, and command substitutions.
pub(crate) const MAX_AST_DEPTH: usize = 32;

/// Failure returned when a shell command cannot be safely parsed into an AST.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ParseError {
    UnterminatedQuote,
    UnterminatedSubstitution,
    UnterminatedGroup,
    UnexpectedToken(String),
    MaxDepthExceeded,
}

/// Top-level parsed shell script consisting of sequential or backgrounded lists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Program {
    pub(crate) statements: Vec<ListItem>,
}

/// Single list entry separated by `;`, `&`, or newline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ListItem {
    AndOr(AndOrList),
    Background(AndOrList),
}

/// Boolean chain of pipelines (`&&` / `||`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AndOrList {
    pub(crate) first: Pipeline,
    pub(crate) rest: Vec<(AndOrOp, Pipeline)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AndOrOp {
    And,
    Or,
}

/// Pipeline of one or more commands joined by `|` or `|&`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Pipeline {
    pub(crate) negated: bool,
    pub(crate) commands: Vec<CommandNode>,
}

/// AST node representing an executable shell command construct.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CommandNode {
    Simple(SimpleCommand),
    Subshell(Program),
    BraceGroup(Program),
    FunctionDef {
        name: String,
        body: Box<CommandNode>,
    },
    Compound {
        #[allow(dead_code)]
        kind: CompoundKind,
        body: Vec<Program>,
        redirects: Vec<Redirect>,
    },
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CompoundKind {
    If,
    For,
    While,
    Until,
    Case,
}

/// Simple command with optional leading `KEY=VAL` assignments, argument words, and redirects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SimpleCommand {
    pub(crate) assignments: Vec<(String, Word)>,
    pub(crate) words: Vec<Word>,
    pub(crate) redirects: Vec<Redirect>,
}

/// Single shell word with both raw source and unquoted literal value plus nested ASTs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Word {
    #[allow(dead_code)]
    pub(crate) raw: String,
    pub(crate) unquoted: String,
    pub(crate) has_dynamic_expansion: bool,
    pub(crate) substitutions: Vec<Program>,
    pub(crate) process_subs: Vec<(ProcSubDir, Program)>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProcSubDir {
    Input,
    Output,
}

/// I/O redirection attached to a command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Redirect {
    #[allow(dead_code)]
    pub(crate) fd: Option<u32>,
    pub(crate) op: RedirectOp,
    pub(crate) target: Word,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RedirectOp {
    Out,
    Append,
    Clobber,
    OutErr,
    AppendOutErr,
    DupOut,
    In,
    InOut,
    HereDoc,
    HereStr,
}

impl RedirectOp {
    /// Returns `true` for operators that create, truncate, or write to a filesystem path.
    #[must_use]
    pub(crate) const fn writes_file(self) -> bool {
        matches!(
            self,
            Self::Out
                | Self::Append
                | Self::Clobber
                | Self::OutErr
                | Self::AppendOutErr
                | Self::InOut
        )
    }
}
