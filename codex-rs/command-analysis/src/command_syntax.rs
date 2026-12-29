//! Argv syntax shared by preflight, search scope checks and Cargo admission.

use codex_shell_command::cmd_lexer;
use codex_shell_command::is_safe_command::RIPGREP_PROGRAMS;

const SEARCH_NOT_PARSEABLE: &str =
    "`rg` search rejected because the shell command could not be parsed precisely enough to verify its search scope. Use direct argv or a statically parseable shell command.";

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
        Some(CommandSyntax::Cmd) => cmd_lexer::plain_commands(&cmd_lexer::inline_script(&command[1..])?),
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
