//! Shell AST 安全分析静态词表与通用模式匹配辅助（自 `shell_ast/analyzer.rs` 拆分）。

#[cfg(test)]
use super::super::ast::RedirectOp;
#[cfg(test)]
use super::super::lexer::{Token, tokenize};

pub(super) const READONLY_VERBS: &[&str] = &[
    "ls", "cat", "head", "tail", "grep", "pwd", "echo", "date", "which", "wc", "uname", "whoami",
    "printf", "true", "false", "dir", "type", "help",
];

pub(super) const WRITE_VERBS: &[&str] = &[
    "rm",
    "mv",
    "cp",
    "ln",
    "install",
    "chmod",
    "chown",
    "touch",
    "truncate",
    "dd",
    "unlink",
    "sed",
    "tee",
    "del",
    "erase",
    "rd",
    "rmdir",
    "move",
    "copy",
    "xcopy",
    "robocopy",
    "remove-item",
    "ri",
    "set-content",
    "sc",
    "out-file",
    "clear-content",
    "cli",
    "add-content",
    "ac",
    "new-item",
    "ni",
    "move-item",
    "mi",
    "copy-item",
    "cpi",
];

pub(super) const WRAPPERS: &[&str] = &[
    "sudo", "doas", "env", "xargs", "nice", "nohup", "command", "busybox", "timeout", "nproc",
    "ionice",
];

pub(super) const WRAPPER_VALUE_FLAGS: &[&str] = &[
    "-u", "-g", "-n", "-s", "-k", "-c", "-p", "-C", "-I", "-J", "-L", "-P", "-d", "-E", "-a",
];

pub(super) const SHELL_BINARIES: &[&str] = &["sh", "bash", "zsh", "dash", "ksh", "ash"];

pub(super) const INTERPRETER_BINARIES: &[&str] = &[
    "perl",
    "python",
    "python3",
    "ruby",
    "node",
    "php",
    "lua",
    "pwsh",
    "powershell",
];

pub(super) const ROOT_TARGETS: &[&str] = &[
    "/", "/*", "/usr", "/etc", "/var", "/bin", "/sbin", "/lib", "/lib64", "/boot", "/sys", "/proc",
    "/dev", "//", "$home", "${home}", "~", "$pwd", "${pwd}", "..", "/..", ".",
];

pub(super) const READONLY_PATH_VERBS: &[&str] =
    &["ls", "cat", "head", "tail", "grep", "wc", "dir", "type"];

pub(super) fn is_shell_c_flag(token: &str) -> bool {
    token == "-c"
        || (token.starts_with('-')
            && !token.starts_with("--")
            && token.len() > 1
            && token[1..].contains('c')
            && token[1..]
                .chars()
                .all(|c| matches!(c, 'c' | 'l' | 'i' | 'e' | 'u' | 'x' | 's')))
}

pub(super) fn code_snippet_is_dangerous(code: &str) -> bool {
    code.contains("rm -rf")
        || code.contains("rm -fr")
        || code.contains("shutil.rmtree")
        || code.contains("os.remove")
        || code.contains("mkfs")
        || code.contains("of=/dev/")
        || code.contains("system(")
        || code.contains("subprocess.call")
        || code.contains("subprocess.run")
        || code.contains("os.system")
        || code.contains("agents.md")
        || code.contains("claude.md")
        || code.contains(".git/")
        || code.contains(".minicoding/")
}

pub(super) fn is_recursive_flag(t: &str) -> bool {
    t == "-r"
        || t == "-R"
        || t == "--recursive"
        || (t.starts_with('-')
            && !t.starts_with("--")
            && t.len() > 1
            && t[1..].chars().any(|c| c == 'r' || c == 'R')
            && t[1..]
                .chars()
                .all(|c| matches!(c, 'r' | 'R' | 'f' | 'F' | 'd' | 'v' | 'i' | 'n')))
}

pub(super) fn is_root_or_system_target(t: &str) -> bool {
    ROOT_TARGETS.contains(&t)
        || t.starts_with("/usr/")
        || t.starts_with("/etc/")
        || t.starts_with("/var/")
        || t.starts_with("/bin/")
        || t.starts_with("/sbin/")
        || t.starts_with("/lib")
        || t.starts_with("/boot/")
        || t.starts_with("/sys/")
        || t.starts_with("/proc/")
        || t.starts_with("/dev/")
        || t.starts_with("$home/")
        || t.starts_with("${home}/")
        || t.starts_with("~/")
        || t.starts_with("$pwd/")
        || t.starts_with("${pwd}/")
}

/// Compatibility word tokenizer backed by the AST lexer (falls back gracefully on malformed quotes).
#[cfg(test)]
#[must_use]
pub(crate) fn tokenize_command(cmd: &str) -> Vec<String> {
    if let Ok(tokens) = tokenize(cmd) {
        return tokens
            .into_iter()
            .filter_map(|t| match t {
                Token::Word(w) => Some(w.unquoted),
                Token::Redirect(_, op) => Some(match op {
                    RedirectOp::Out => ">".to_string(),
                    RedirectOp::Append => ">>".to_string(),
                    RedirectOp::Clobber => ">|".to_string(),
                    RedirectOp::OutErr | RedirectOp::DupOut => ">&".to_string(),
                    RedirectOp::AppendOutErr => "&>>".to_string(),
                    RedirectOp::In => "<".to_string(),
                    RedirectOp::InOut => "<>".to_string(),
                    RedirectOp::HereDoc => "<<".to_string(),
                    RedirectOp::HereStr => "<<<".to_string(),
                }),
                Token::Pipe => Some("|".to_string()),
                Token::PipeAmp => Some("|&".to_string()),
                Token::Semi => Some(";".to_string()),
                Token::DoubleSemi => Some(";;".to_string()),
                Token::Amp => Some("&".to_string()),
                Token::AndIf => Some("&&".to_string()),
                Token::OrIf => Some("||".to_string()),
                Token::LParen => Some("(".to_string()),
                Token::RParen => Some(")".to_string()),
                Token::Newline => None,
            })
            .collect();
    }
    cmd.split_whitespace().map(str::to_string).collect()
}
