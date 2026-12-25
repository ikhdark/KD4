//! Argv syntax shared by preflight, search scope checks and Cargo admission.

use std::borrow::Cow;

use codex_shell_command::is_safe_command::RIPGREP_PROGRAMS;

const SEARCH_NOT_PARSEABLE: &str =
    "`rg` search rejected because the shell command could not be parsed precisely enough to verify its search scope. Use direct argv or a statically parseable shell command.";

pub(super) fn extract_cmd_command(command: &[String]) -> Option<Cow<'_, str>> {
    for (index, arg) in command.iter().skip(1).enumerate() {
        let trimmed = arg.trim();
        if trimmed.eq_ignore_ascii_case("/c") || trimmed.eq_ignore_ascii_case("/k") {
            return command_tail(command, index + 2);
        }
        if let Some(script) = codex_shell_command::cmd_lexer::cmd_switch_inline_script(trimmed) {
            // Inline /c and /k start the same command-line tail as a separate
            // switch. Later launch arguments remain part of that source.
            return Some(match command_tail(command, index + 2) {
                Some(tail) => Cow::Owned(format!("{script} {tail}")),
                None => Cow::Borrowed(script),
            });
        }
    }
    None
}

fn command_tail(command: &[String], start: usize) -> Option<Cow<'_, str>> {
    match command.get(start..) {
        Some([]) | None => None,
        Some([script]) => Some(Cow::Borrowed(script.as_str())),
        Some(args) => Some(Cow::Owned(args.join(" "))),
    }
}

/// Parser dispatch for actual argv. This never selects a launch executable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandSyntax {
    PowerShell,
    Cmd,
    Posix,
}

pub fn direct_shell_syntax(command: &[String]) -> Option<CommandSyntax> {
    let program = command.first().map(|program| program_name(program))?;
    if program.eq_ignore_ascii_case("pwsh") || program.eq_ignore_ascii_case("powershell") {
        Some(CommandSyntax::PowerShell)
    } else if program.eq_ignore_ascii_case("cmd") || program.eq_ignore_ascii_case("cmd.exe") {
        Some(CommandSyntax::Cmd)
    } else if ["bash", "zsh", "sh"].iter().any(|name| program.eq_ignore_ascii_case(name)) {
        Some(CommandSyntax::Posix)
    } else {
        None
    }
}

pub(super) fn argv_commands(command: &[String], syntax: Option<CommandSyntax>) -> Option<Vec<Vec<String>>> {
    match syntax {
        Some(CommandSyntax::Posix) => codex_shell_command::bash::parse_shell_lc_plain_commands(command),
        Some(CommandSyntax::PowerShell) => {
            codex_shell_command::powershell::parse_powershell_command_into_plain_commands(command)
        }
        Some(CommandSyntax::Cmd) => parse_cmd_plain_commands(command),
        None => {
            if command.is_empty() {
                Some(Vec::new())
            } else {
                Some(vec![command.to_vec()])
            }
        }
    }
}

pub fn rg_argv_commands(command: &[String]) -> Result<Vec<Vec<String>>, String> {
    match argv_commands(command, direct_shell_syntax(command)) {
        Some(commands) => Ok(commands),
        None if command_may_invoke_rg(command) => Err(
            SEARCH_NOT_PARSEABLE
                .to_string(),
        ),
        None => Ok(Vec::new()),
    }
}

fn command_may_invoke_rg(command: &[String]) -> bool {
    command.iter().any(|argument| {
        argument
            .split(|ch: char| {
                ch.is_whitespace()
                    || matches!(
                        ch,
                        '|' | '&' | ';' | '(' | ')' | '{' | '}' | '<' | '>' | '"' | '\''
                    )
            })
            .map(|token| token.trim_matches([',', '`']))
            .any(is_rg_program)
    })
}

fn parse_cmd_plain_commands(command: &[String]) -> Option<Vec<Vec<String>>> {
    let script = extract_cmd_command(command)?;
    split_cmd_plain_commands(script.as_ref())
}

/// Conservative PowerShell source ownership for admission, not argv or exit
/// proof. Quoted data stays whole; only active separators and subexpressions
/// introduce possible commands. No shell process is launched.
pub(super) fn possible_powershell_commands(script: &str) -> Vec<Vec<String>> {
    fn finish(commands: &mut Vec<Vec<String>>, words: &mut Vec<String>, word: &mut String) {
        if !word.is_empty() {
            words.push(std::mem::take(word));
        }
        if !words.is_empty() {
            commands.push(std::mem::take(words));
        }
    }

    let mut commands = Vec::new();
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut subexpressions = Vec::new();
    let mut chars = script.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == char::from(96) && quote != Some('\'') {
            if let Some(escaped) = chars.next() {
                word.push(escaped);
            }
            continue;
        }
        if ch == '<' && quote.is_none() && chars.peek() == Some(&'#') {
            chars.next();
            while let Some(ch) = chars.next() {
                if ch == '#' && chars.peek() == Some(&'>') {
                    chars.next();
                    break;
                }
            }
            continue;
        }
        if ch == '#' && quote.is_none() && word.is_empty() {
            for ch in chars.by_ref() {
                if ch == '\n' {
                    break;
                }
            }
            finish(&mut commands, &mut words, &mut word);
            continue;
        }
        if ch == '$' && quote != Some('\'') && chars.peek() == Some(&'(') {
            chars.next();
            subexpressions.push(quote.take());
            finish(&mut commands, &mut words, &mut word);
            continue;
        }
        if matches!(ch, '\'' | '"') {
            if quote == Some(ch) {
                if ch == '\'' && chars.peek() == Some(&'\'') {
                    chars.next();
                    word.push('\'');
                } else {
                    quote = None;
                }
            } else if quote.is_none() {
                quote = Some(ch);
            } else {
                word.push(ch);
            }
            continue;
        }
        if quote.is_some() {
            word.push(ch);
            continue;
        }
        if matches!(ch, ';' | '|' | '&' | '(' | ')' | '{' | '}' | '\r' | '\n') {
            finish(&mut commands, &mut words, &mut word);
            if ch == ')'
                && let Some(previous) = subexpressions.pop()
            {
                quote = previous;
            }
        } else if ch.is_whitespace() {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
        } else {
            word.push(ch);
        }
    }
    finish(&mut commands, &mut words, &mut word);
    for argv in &mut commands {
        if argv.first().is_some_and(|word| word.starts_with('$')) {
            if let Some(index) = argv.iter().position(|word| word == "=") {
                argv.drain(..=index);
            } else if let Some((_, value)) = argv[0].split_once('=') {
                argv[0] = value.to_owned();
            }
        }
    }
    commands
}

fn split_cmd_plain_commands(script: &str) -> Option<Vec<Vec<String>>> {
    split_cmd_commands(script, true)
}

/// Keep CMD command boundaries for possible-build admission even when shell
/// state cannot be lowered precisely. This is not an argv or environment proof.
pub(super) fn possible_cmd_commands(script: &str) -> Option<Vec<Vec<String>>> {
    split_cmd_commands(script, false)
}

fn split_cmd_commands(script: &str, require_plain: bool) -> Option<Vec<Vec<String>>> {
    use codex_shell_command::cmd_lexer::{self, Action, Context};

    let mut commands = cmd_lexer::split(script, |ch, context, chars| {
        match (context, ch) {
            (Context::Escaped, '\r' | '\n') => {
                if require_plain {
                    return None;
                }
                if ch == '\r' {
                    chars.next_if_eq(&'\n');
                }
                Some(Action::Skip)
            }
            (Context::Escaped, _) => Some(Action::Literal),
            // Expansion and blocks need native grammar/state proof even when
            // quoted. A possible build is not authority to lower plain argv.
            (_, '%' | '!' | '(' | ')') if require_plain => None,
            (Context::Plain, '(' | ')') => Some(Action::Boundary),
            (Context::Plain, '<' | '>') if require_plain => None,
            (Context::Plain, '<' | '>') => {
                chars.next_if_eq(&ch);
                cmd_lexer::skip_cmd_redirection_target(chars)?;
                Some(Action::Redirect)
            }
            _ => Some(Action::Literal),
        }
    })?;
    if require_plain
        && commands.iter().any(|argv| {
            argv.first().is_some_and(|program| {
                matches!(
                    program.to_ascii_lowercase().as_str(),
                    "call" | "for" | "if" | "rem" | "set" | "cmd"
                ) || program.starts_with('@')
            })
        })
    {
        return None;
    }
    if !require_plain {
        for argv in &mut commands {
            if let Some(program) = argv.first_mut() {
                *program = program.trim_start_matches('@').to_string();
            }
        }
    }
    Some(commands)
}

pub(super) fn is_rg_program(program: &str) -> bool {
    let name = program_name(program);
    matches_ignore_ascii_case(name, &RIPGREP_PROGRAMS) || name.eq_ignore_ascii_case("ripgrep")
}

/// Programs whose option lints and repairs share ripgrep's option arity.
pub(super) fn is_rg_or_grep(program: &str) -> bool {
    matches_ignore_ascii_case(program, &RIPGREP_PROGRAMS) || program.eq_ignore_ascii_case("grep")
}

pub(super) use codex_shell_command::is_safe_command::rg_option_consumes_next;

pub(super) fn program_name(program: &str) -> &str {
    let program = strip_matching_quotes(program.trim());
    let file_name = program.rsplit(['/', '\\']).next().unwrap_or(program);
    let file_name = strip_matching_quotes(file_name);
    match file_name.rsplit_once('.') {
        Some((stem, extension)) if is_windows_executable_extension(extension) => stem,
        _ => file_name,
    }
}

fn strip_matching_quotes(value: &str) -> &str {
    if value.len() < 2 {
        return value;
    }
    let bytes = value.as_bytes();
    if matches!(
        (bytes.first(), bytes.last()),
        (Some(b'"'), Some(b'"')) | (Some(b'\''), Some(b'\''))
    ) {
        &value[1..value.len() - 1]
    } else {
        value
    }
}

fn is_windows_executable_extension(extension: &str) -> bool {
    matches_ignore_ascii_case(extension, &["bat", "cmd", "com", "exe"])
}

pub(super) fn matches_ignore_ascii_case(value: &str, candidates: &[&str]) -> bool {
    candidates
        .iter()
        .any(|candidate| value.eq_ignore_ascii_case(candidate))
}
