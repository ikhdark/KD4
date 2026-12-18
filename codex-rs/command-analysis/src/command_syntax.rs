//! Argv syntax shared by preflight, search scope checks and Cargo admission.

use std::borrow::Cow;

pub(super) fn extract_cmd_command(command: &[String]) -> Option<Cow<'_, str>> {
    for (index, arg) in command.iter().skip(1).enumerate() {
        let trimmed = arg.trim();
        if trimmed.eq_ignore_ascii_case("/c") || trimmed.eq_ignore_ascii_case("/k") {
            return command_tail(command, index + 2);
        }
        if let Some(script) = cmd_switch_inline_script(trimmed) {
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

fn cmd_switch_inline_script(arg: &str) -> Option<&str> {
    ["/c", "/k"].iter().find_map(|switch| {
        arg.get(..switch.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(switch))
            .then(|| arg[switch.len()..].trim_start())
            .filter(|script| !script.is_empty())
    })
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
            "`rg` search rejected because the shell command could not be parsed precisely enough to verify its search scope. Use direct argv or a statically parseable shell command."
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
            if !words.is_empty() {
                commands.push(std::mem::take(&mut words));
            }
            continue;
        }
        if ch == '$' && quote != Some('\'') && chars.peek() == Some(&'(') {
            chars.next();
            subexpressions.push(quote.take());
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
            if !words.is_empty() {
                commands.push(std::mem::take(&mut words));
            }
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
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
            if !words.is_empty() {
                commands.push(std::mem::take(&mut words));
            }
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
    if !word.is_empty() {
        words.push(word);
    }
    if !words.is_empty() {
        commands.push(words);
    }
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
    let mut commands = Vec::new();
    let mut words = Vec::new();
    let mut word = String::new();
    let mut started = false;
    let mut quoted = false;
    let mut chars = script.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            // Expansion, blocks, CALL and non-plain builtins need a native
            // grammar/state proof, not literal path or lint authority.
            '%' | '!' | '(' | ')' if require_plain => return None,
            '"' => {
                quoted = !quoted;
                started = true;
            }
            '^' if !quoted => {
                let escaped = chars.next()?;
                if matches!(escaped, '\r' | '\n') {
                    if require_plain {
                        return None;
                    }
                    if escaped == '\r' && chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    continue;
                }
                word.push(escaped);
                started = true;
            }
            '<' | '>' if !quoted && require_plain => return None,
            '<' | '>' if !quoted => {
                if started {
                    if word.chars().all(|ch| ch.is_ascii_digit()) {
                        word.clear();
                    } else {
                        words.push(std::mem::take(&mut word));
                    }
                    started = false;
                }
                if chars.peek() == Some(&ch) {
                    chars.next();
                }
                skip_cmd_redirection_target(&mut chars)?;
            }
            '&' | '|' | '(' | ')' | '\r' | '\n' if !quoted => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
                if !words.is_empty() {
                    commands.push(std::mem::take(&mut words));
                }
                if chars.peek() == Some(&ch) {
                    chars.next();
                }
            }
            ch if ch.is_whitespace() && !quoted => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            _ => {
                word.push(ch);
                started = true;
            }
        }
    }
    if quoted {
        return None;
    }
    if started {
        words.push(word);
    }
    if !words.is_empty() {
        commands.push(words);
    }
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

fn skip_cmd_redirection_target(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<()> {
    while chars.peek().is_some_and(|ch| matches!(*ch, ' ' | '\t')) {
        chars.next();
    }
    // Descriptor duplication, such as `2>&1`, is not a command separator.
    if chars.peek() == Some(&'&') {
        chars.next();
    }
    let mut started = false;
    let mut quoted = false;
    while let Some(&ch) = chars.peek() {
        match ch {
            '"' => quoted = !quoted,
            '^' if !quoted => {
                chars.next();
                chars.next()?;
                started = true;
                continue;
            }
            '&' | '|' | '(' | ')' | '<' | '>' | '\r' | '\n' if !quoted => break,
            ch if ch.is_whitespace() && !quoted => break,
            _ => {}
        }
        chars.next();
        started = true;
    }
    (started && !quoted).then_some(())
}

pub(super) fn is_rg_program(program: &str) -> bool {
    matches_ignore_ascii_case(program_name(program), &["rg", "rga", "ripgrep"])
}

pub(super) fn rg_option_consumes_next(arg: &str) -> bool {
    matches!(
        arg,
        "-A" | "--after-context"
            | "-B"
            | "--before-context"
            | "-C"
            | "--context"
            | "--context-separator"
            | "--color"
            | "--colors"
            | "-d"
            | "--max-depth"
            | "--maxdepth"
            | "--dfa-size-limit"
            | "-e"
            | "--regexp"
            | "-E"
            | "--encoding"
            | "--engine"
            | "-f"
            | "--file"
            | "--field-context-separator"
            | "--field-match-separator"
            | "-g"
            | "--glob"
            | "--iglob"
            | "--ignore-file"
            | "--hostname-bin"
            | "--hyperlink-format"
            | "-j"
            | "--threads"
            | "-m"
            | "--max-count"
            | "-M"
            | "--max-columns"
            | "--max-filesize"
            | "--path-separator"
            | "--pre"
            | "--pre-glob"
            | "-r"
            | "--replace"
            | "--regex-size-limit"
            | "--sort"
            | "--sortr"
            | "-t"
            | "--type"
            | "--type-add"
            | "--type-clear"
            | "-T"
            | "--type-not"
    )
}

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
