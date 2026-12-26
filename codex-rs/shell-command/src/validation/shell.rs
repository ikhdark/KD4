//! Literal shell boundaries and supported execution wrappers.

/// Only a standalone deterministic command may authenticate a receipt. In
/// particular, `runner; echo receipt`, pipelines, and shell expansion cannot.
pub fn standalone_argv(script: &str) -> Option<Vec<String>> {
    let tree = crate::bash::try_parse_shell(script)?;
    let (mut commands, operators) =
        crate::bash::try_parse_word_only_commands_with_operators(&tree, script)?;
    (commands.len() == 1 && operators.is_empty()).then(|| commands.remove(0))
}

/// Preserve PowerShell literal arguments instead of applying POSIX escaping.
/// Reuse the syntax owner's single-command proof: pipelines, redirections,
/// expressions and compound scripts cannot authenticate a runner receipt.
pub fn standalone_powershell_argv(script: &str) -> Option<Vec<String>> {
    crate::command_safety::try_parse_powershell_ast_analysis(
        &crate::PowershellAnalysisScope::selected_executable(), script,
    )?
        .direct_argv
        .map(|candidate| candidate.argv)
}

pub(super) fn split_deterministic_script(script: &str) -> Option<(Vec<&str>, bool)> {
    split_script(script, false)
}

pub(super) fn split_script(script: &str, allow_pipelines: bool) -> Option<(Vec<&str>, bool)> {
    if script.contains("$(") || script.contains("${") || script.contains('`') {
        return None;
    }
    let bytes = script.as_bytes();
    let mut commands = Vec::new();
    let mut start = 0;
    let mut index = 0;
    let mut quoting = QuoteState::default();
    // Separators inside a statement block or condition belong to that
    // statement; only top-level separators delimit commands.
    let mut closers = Vec::new();
    let mut success_chain = true;
    while index < bytes.len() {
        let byte = bytes[index];
        if !quoting.is_syntax(byte) {
            index += 1;
            continue;
        }
        match byte {
            b'(' => closers.push(b')'),
            b'{' => closers.push(b'}'),
            // A stray closer stays literal; a mismatched one leaves the
            // command boundaries unknowable.
            b')' | b'}' if !closers.is_empty() && closers.pop() != Some(byte) => {
                return None;
            }
            _ => {}
        }
        let separator_length = match byte {
            b';' | b'\r' | b'\n' => 1,
            b'&' if bytes.get(index + 1) == Some(&b'&') => 2,
            b'|' if bytes.get(index + 1) == Some(&b'|') => 2,
            b'|' if allow_pipelines => 1,
            b'&' | b'|' => return None,
            _ => 0,
        };
        if separator_length == 0 || !closers.is_empty() {
            index += separator_length.max(1);
            continue;
        }
        success_chain &= byte == b'&';
        commands.push(&script[start..index]);
        index += separator_length;
        if byte == b'\r' && bytes.get(index) == Some(&b'\n') {
            index += 1;
        }
        start = index;
    }
    if !quoting.is_closed() || !closers.is_empty() {
        return None;
    }
    commands.push(&script[start..]);
    Some((commands, success_chain))
}

/// Tracks shell quoting so separator and bracket scanning only sees syntax.
#[derive(Default)]
struct QuoteState {
    quote: Option<u8>,
    escaped: bool,
}

impl QuoteState {
    /// Consumes `byte` and returns whether it is unquoted, unescaped syntax.
    fn is_syntax(&mut self, byte: u8) -> bool {
        if self.escaped {
            self.escaped = false;
            return false;
        }
        if byte == b'\\' && self.quote != Some(b'\'') {
            self.escaped = true;
            return false;
        }
        if matches!(byte, b'\'' | b'"') {
            match self.quote {
                Some(active) if active == byte => self.quote = None,
                None => self.quote = Some(byte),
                Some(_) => {}
            }
            return false;
        }
        self.quote.is_none()
    }

    fn is_closed(&self) -> bool {
        self.quote.is_none() && !self.escaped
    }
}

/// Returns the conditions and block bodies of a complete PowerShell
/// `if (...) { ... }` statement, including `elseif` and `else` clauses.
pub(super) fn powershell_if_statement_parts(command: &str) -> Option<Vec<&str>> {
    let mut parts = Vec::new();
    let mut clause = strip_statement_keyword(command, "if")?;
    loop {
        let (condition, after_condition) = bracketed_prefix(clause.trim_start(), b'(')?;
        let (body, after_body) = bracketed_prefix(after_condition.trim_start(), b'{')?;
        parts.extend([condition, body]);
        let after_body = after_body.trim_start();
        if after_body.is_empty() {
            return Some(parts);
        }
        if let Some(next) = strip_statement_keyword(after_body, "elseif") {
            clause = next;
            continue;
        }
        let else_clause = strip_statement_keyword(after_body, "else")?;
        let (body, rest) = bracketed_prefix(else_clause.trim_start(), b'{')?;
        parts.push(body);
        return rest.trim().is_empty().then_some(parts);
    }
}

/// Returns the body of a segment that is entirely one `( ... )` or
/// `{ ... }` group, such as a subshell.
pub(super) fn grouped_command_body(command: &str) -> Option<&str> {
    let open = *command.as_bytes().first()?;
    if !matches!(open, b'(' | b'{') {
        return None;
    }
    let (body, rest) = bracketed_prefix(command, open)?;
    rest.trim().is_empty().then_some(body)
}

fn strip_statement_keyword<'a>(text: &'a str, keyword: &str) -> Option<&'a str> {
    let rest = text
        .get(..keyword.len())
        .filter(|head| head.eq_ignore_ascii_case(keyword))
        .map(|_| &text[keyword.len()..])?;
    // `ifconfig` or `else-branch` is a command name, not a keyword.
    rest.starts_with(|character: char| character.is_whitespace() || matches!(character, '(' | '{'))
        .then_some(rest)
}

/// Splits `text` after the bracket pair it opens with, honoring quotes and
/// nested brackets, into the enclosed text and the remainder.
fn bracketed_prefix(text: &str, open: u8) -> Option<(&str, &str)> {
    if text.as_bytes().first() != Some(&open) {
        return None;
    }
    let mut quoting = QuoteState::default();
    let mut closers = Vec::new();
    for (index, byte) in text.bytes().enumerate() {
        if !quoting.is_syntax(byte) {
            continue;
        }
        match byte {
            b'(' => closers.push(b')'),
            b'{' => closers.push(b'}'),
            b')' | b'}' => {
                if closers.pop() != Some(byte) {
                    return None;
                }
                if closers.is_empty() {
                    return Some((&text[1..index], &text[index + 1..]));
                }
            }
            _ => {}
        }
    }
    None
}

pub(super) enum PosixShellInvocation<'a> {
    Command(&'a str),
    SyntaxCheck,
    Other,
}

pub(super) fn executing_posix_shell_script(args: &[String]) -> Option<&str> {
    match posix_shell_invocation(args)? {
        PosixShellInvocation::Command(script) => Some(script),
        PosixShellInvocation::SyntaxCheck | PosixShellInvocation::Other => None,
    }
}

/// Resolve supported options before the first operand. `-c` does not stop
/// option parsing: `-n` still selects syntax-only mode until a later `+n`.
pub(super) fn posix_shell_invocation(args: &[String]) -> Option<PosixShellInvocation<'_>> {
    let invocation = |noexec, command_string, operand| {
        if noexec {
            PosixShellInvocation::SyntaxCheck
        } else if let (true, Some(script)) = (command_string, operand) {
            PosixShellInvocation::Command(script)
        } else {
            PosixShellInvocation::Other
        }
    };
    let mut command_string = false;
    let mut noexec = false;
    let mut args = args.iter();
    while let Some(argument) = args.next() {
        if argument == "--" {
            return Some(invocation(noexec, command_string, args.next().map(String::as_str)));
        }
        if matches!(
            argument.as_str(),
            "--norc" | "--noprofile" | "--posix" | "--login"
        ) {
            continue;
        }
        let (enabled, flags) = if let Some(flags) = argument.strip_prefix('-') {
            (true, flags)
        } else if let Some(flags) = argument.strip_prefix('+') {
            (false, flags)
        } else {
            return Some(invocation(noexec, command_string, Some(argument.as_str())));
        };
        if flags.is_empty() || flags.starts_with('-') {
            return None;
        }
        let mut flags = flags.chars().peekable();
        while let Some(flag) = flags.next() {
            match flag {
                'c' if enabled => command_string = true,
                'n' => noexec = enabled,
                'o' if flags.peek().is_none() => match args.next()?.as_str() {
                    "noexec" => noexec = enabled,
                    "errexit" | "nounset" | "pipefail" | "xtrace" | "noglob" | "noclobber"
                    | "verbose" => {}
                    _ => return None,
                },
                'a' | 'b' | 'e' | 'f' | 'h' | 'k' | 'l' | 'm' | 'p' | 'r' | 'u' | 'v' | 'x'
                | 'B' | 'C' | 'E' | 'H' | 'P' | 'T' => {}
                // Interactive, dump/inspection, stdin and unknown modes are
                // not a proof that this command string ran to completion.
                _ => return None,
            }
        }
    }
    Some(invocation(noexec, command_string, None))
}

/// Static execution-envelope decoding. Unsupported target-changing modes stay opaque.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionWrapper {
    Child(usize),
    NonExecution,
    Opaque,
}

/// Wrapper names understood by [`decode_execution_wrapper`]. Callers own
/// executable normalization and the consequences of an opaque wrapper.
pub fn is_execution_wrapper(binary: &str) -> bool {
    matches!(binary, "env" | "command" | "time" | "exec" | "rustup")
}

pub fn decode_execution_wrapper(binary: &str, args: &[String]) -> ExecutionWrapper {
    if binary == "rustup" {
        let mut index = 0;
        while args
            .get(index)
            .is_some_and(|arg| matches!(arg.as_str(), "-q" | "--quiet" | "-v" | "--verbose"))
        {
            index += 1;
        }
        // `which` only prints where a tool lives; its operand is not launched.
        let subcommand = args.get(index..).unwrap_or_default().iter()
            .find(|arg| !arg.starts_with('+'));
        if subcommand.is_some_and(|arg| arg == "which") {
            return ExecutionWrapper::NonExecution;
        }
        if args.get(index).is_none_or(|arg| arg != "run") {
            return ExecutionWrapper::Opaque;
        }
        index += 1;
        if args.get(index).is_some_and(|arg| arg == "--install") {
            index += 1;
        }
        if args
            .get(index)
            .is_none_or(|arg| arg.is_empty() || arg.starts_with('-'))
        {
            return ExecutionWrapper::Opaque;
        }
        index += 1; // toolchain, not a command or a test selector
        if args.get(index).is_some_and(|arg| arg == "--") {
            index += 1;
        }
        return if args.get(index).is_some_and(|arg| !arg.starts_with('-')) {
            ExecutionWrapper::Child(index)
        } else {
            ExecutionWrapper::Opaque
        };
    }
    let mut index = 0;
    let mut options = true;
    while let Some(arg) = args.get(index) {
        if options && arg == "--" {
            options = false;
            index += 1;
            continue;
        }
        if binary == "env" && is_shell_assignment(arg) {
            options = false;
            index += 1;
            continue;
        }
        if !options || !arg.starts_with('-') {
            return ExecutionWrapper::Child(index);
        }
        match (binary, arg.as_str()) {
            ("command", "-v" | "-V") | ("env" | "time", "--help" | "--version") => {
                return ExecutionWrapper::NonExecution;
            }
            ("command", "-p")
            | ("exec", "-c" | "-l")
            | ("env", "-i" | "--ignore-environment" | "-")
            | (
                "time",
                "-p" | "--portability" | "-v" | "--verbose" | "-a" | "--append" | "-q" | "--quiet",
            ) => {
                index += 1;
            }
            ("env", "-u" | "--unset" | "-C" | "--chdir")
            | ("exec", "-a")
            | ("time", "-o" | "--output" | "-f" | "--format") => {
                if args.get(index + 1).is_none() {
                    return ExecutionWrapper::Opaque;
                }
                index += 2;
            }
            ("env", _)
                if arg.starts_with("--unset=")
                    || arg.starts_with("--chdir=")
                    || (arg.starts_with("-u") && arg.len() > 2)
                    || (arg.starts_with("-C") && arg.len() > 2) =>
            {
                index += 1;
            }
            ("time", _) if arg.starts_with("--output=") || arg.starts_with("--format=") => {
                index += 1;
            }
            _ => return ExecutionWrapper::Opaque,
        }
    }
    ExecutionWrapper::Opaque
}

pub(super) fn is_shell_assignment(argument: &str) -> bool {
    let Some((name, _)) = argument.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name.chars().enumerate().all(|(index, character)| {
            character == '_'
                || character.is_ascii_alphanumeric() && (index > 0 || !character.is_ascii_digit())
        })
}
