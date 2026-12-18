use crate::bash::extract_bash_command;
use crate::bash::try_parse_shell;
use crate::bash::try_parse_word_only_commands_with_operators;
use crate::powershell::extract_trusted_noprofile_powershell_command;
use codex_protocol::parse_command::ParsedCommand;
use shlex::split as shlex_split;
use shlex::try_join as shlex_try_join;
use std::path::Path;
use std::path::PathBuf;
use utilities::drop_small_formatting_commands;
use utilities::summarize_main_tokens;

mod utilities;

pub fn shlex_join(tokens: &[String]) -> String {
    shlex_try_join(tokens.iter().map(String::as_str))
        .unwrap_or_else(|_| "<command included NUL byte>".to_string())
}

/// Extracts a display-safe shell wrapper and script. PowerShell wrappers are collapsed only when
/// profiles are disabled and the requested executable resolves to the trusted host.
pub fn extract_shell_command(command: &[String]) -> Option<(&str, &str)> {
    extract_bash_command(command).or_else(|| extract_trusted_noprofile_powershell_command(command))
}

/// Parses metadata out of an arbitrary command.
/// These commands are model driven and could include just about anything.
/// The parsing is slightly lossy due to the ~infinite expressiveness of an arbitrary command.
/// The goal of the parsed metadata is to be able to provide the user with a human readable gis
/// of what it is doing.
pub fn parse_command(command: &[String]) -> Vec<ParsedCommand> {
    summarize_parsed_command(command, None)
}

// The callback combines a path with the effective `cd` path, or with an
// empty base for the first `cd`. A failed rebase yields unknown metadata.
type PathRebase<'a> = dyn Fn(&Path, &Path) -> Option<PathBuf> + 'a;

/// Parses display metadata with executor-specific path rebasing after `cd`.
/// Read operands without a preceding `cd` remain in their original spelling.
pub fn parse_command_with_path_rebase(
    command: &[String],
    rebase: &PathRebase<'_>,
) -> Vec<ParsedCommand> {
    summarize_parsed_command(command, Some(rebase))
}

fn summarize_parsed_command(command: &[String], rebase: Option<&PathRebase<'_>>) -> Vec<ParsedCommand> {
    // Parse and then collapse consecutive duplicate commands to avoid redundant summaries.
    let mut parsed = parse_command_impl_with_path_rebase(command, rebase);
    if parsed
        .iter()
        .any(|cmd| matches!(cmd, ParsedCommand::Unknown { .. }))
    {
        vec![single_unknown_for_command(command)]
    } else {
        parsed.dedup();
        parsed
    }
}

fn single_unknown_for_command(command: &[String]) -> ParsedCommand {
    if let Some((_, shell_command)) = extract_shell_command(command) {
        ParsedCommand::Unknown {
            cmd: shell_command.to_string(),
        }
    } else {
        ParsedCommand::Unknown {
            cmd: shlex_join(command),
        }
    }
}


pub fn parse_command_impl(command: &[String]) -> Vec<ParsedCommand> {
    parse_command_impl_with_path_rebase(command, None)
}

fn parse_command_impl_with_path_rebase(
    command: &[String],
    rebase: Option<&PathRebase<'_>>,
) -> Vec<ParsedCommand> {
    if let Some(commands) = parse_shell_lc_commands(command, rebase) {
        return commands;
    }

    if let Some((_, script)) = extract_trusted_noprofile_powershell_command(command) {
        return vec![ParsedCommand::Unknown {
            cmd: script.to_string(),
        }];
    }

    // Native argv has no shell operators. Only a parsed shell wrapper can
    // assign control-flow meaning to a token such as "|" or "&&".
    vec![summarize_main_tokens(command)]
}

/// Summarize source-ordered commands with one shared cwd/rebasing policy.
fn summarize_commands(
    parts: &[Vec<String>],
    rebase: Option<&PathRebase<'_>>,
) -> Option<Vec<ParsedCommand>> {
    let mut commands = Vec::new();
    let mut cwd: Option<PathBuf> = None;
    for tokens in parts {
        if let Some((head, tail)) = tokens.split_first()
            && head == "cd"
        {
            // A lexical rebase can't distinguish logical and physical cwd
            // resolution when cd traverses a parent after a symlink.
            let dir = cd_target(tail)?;
            if let Some(rebase) = rebase {
                let base = cwd.as_deref().unwrap_or_else(|| Path::new(""));
                cwd = Some(rebase(base, Path::new(dir))?);
            } else {
                push_summary_path(cwd.get_or_insert_with(PathBuf::new), dir);
            }
            continue;
        }
        let parsed = summarize_main_tokens(tokens);
        let parsed = match parsed {
            ParsedCommand::Read { cmd, name, path } => {
                if let Some(base) = &cwd {
                    // Executor rebasing may normalize parents lexically; the
                    // actual file lookup could instead traverse a symlink.
                    if has_parent_component(&path.to_string_lossy()) {
                        return None;
                    }
                    let path = if let Some(rebase) = rebase {
                        rebase(base, &path)?
                    } else if is_abs_like(&path.to_string_lossy()) {
                        path
                    } else {
                        base.join(path)
                    };
                    ParsedCommand::Read { cmd, name, path }
                } else {
                    ParsedCommand::Read { cmd, name, path }
                }
            }
            other => other,
        };
        commands.push(parsed);
    }

    simplify_commands(&mut commands);
    Some(commands)
}

fn simplify_commands(commands: &mut Vec<ParsedCommand>) {
    let mut remaining = commands.len();
    let mut kept = false;
    commands.retain(|command| {
        let discard = remaining > 1
            && match command {
                ParsedCommand::Unknown { cmd } => shlex_split(cmd).is_some_and(|tokens| {
                    matches!(tokens.first().map(String::as_str), Some("true"))
                        || (!kept && tokens.first().is_some_and(|token| token == "echo"))
                }),
                _ => false,
            };
        if discard {
            remaining -= 1;
        } else {
            kept = true;
        }
        !discard
    });
}

fn cd_target(args: &[String]) -> Option<&str> {
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            i += 1;
            break;
        }
        if matches!(arg.as_str(), "-L" | "-P") {
            i += 1;
            continue;
        }
        if arg.starts_with('-') {
            return None;
        }
        break;
    }
    match &args[i..] {
        [target] if !target.is_empty() && target != "-" && !has_parent_component(target) => {
            Some(target)
        }
        _ => None,
    }
}

fn has_parent_component(path: &str) -> bool {
    // This boundary may receive either executor path convention.
    let path = match path.as_bytes() {
        [drive, b':', ..] if drive.is_ascii_alphabetic() => &path[2..],
        _ => path,
    };
    path.split(['/', '\\']).any(|part| part == "..")
}

fn parse_shell_lc_commands(
    original: &[String],
    rebase: Option<&PathRebase<'_>>,
) -> Option<Vec<ParsedCommand>> {
    // Only handle bash/zsh here; PowerShell is stripped separately without bash parsing.
    let (_, script) = extract_bash_command(original)?;
    Some(parse_shell_script_with_path_rebase(script, rebase))
}

/// Parses command metadata from a Bash-compatible shell script.
pub fn parse_shell_script(script: &str) -> Vec<ParsedCommand> {
    parse_shell_script_with_path_rebase(script, None)
}

fn parse_shell_script_with_path_rebase(
    script: &str,
    rebase: Option<&PathRebase<'_>>,
) -> Vec<ParsedCommand> {
    if let Some(tree) = try_parse_shell(script)
        && let Some((all_commands, operators)) =
            try_parse_word_only_commands_with_operators(&tree, script)
        && !all_commands.is_empty()
    {
        let single_command_text = if all_commands.len() == 1 {
            shlex_join(&all_commands[0])
        } else {
            String::new()
        };
        let has_pipe = operators.iter().any(|op| op == "|");
        let has_alternate_flow = operators.iter().any(|op| matches!(op.as_str(), "||" | ";"));
        let has_sed_n = all_commands.iter().any(|words| {
            words.first().is_some_and(|word| word == "sed")
                && words.get(1).is_some_and(|word| word == "-n")
        });
        // Only a successful cd followed by && establishes the next command's cwd.
        if all_commands.iter().enumerate().any(|(index, words)| {
            words.first().is_some_and(|word| word == "cd")
                && (operators.get(index).is_none_or(|op| op != "&&")
                    || index
                        .checked_sub(1)
                        .and_then(|i| operators.get(i))
                        .is_some_and(|op| op == "|")
                    || has_alternate_flow
                    || cd_target(&words[1..]).is_none())
        }) {
            return vec![ParsedCommand::Unknown {
                cmd: script.to_string(),
            }];
        }
        // Strip small formatting helpers (e.g., head/tail/awk/wc/etc) so we
        // bias toward the primary command when pipelines are present.
        // First, drop obvious small formatting helpers (e.g., wc/awk/etc).
        let had_multiple_commands = all_commands.len() > 1;
        // Commands arrive in source order; drop formatting helpers while preserving it.
        let filtered_commands = drop_small_formatting_commands(all_commands, &operators);
        if filtered_commands.is_empty() {
            return vec![ParsedCommand::Unknown {
                cmd: script.to_string(),
            }];
        }
        let Some(mut commands) = summarize_commands(&filtered_commands, rebase) else {
            return vec![ParsedCommand::Unknown {
                cmd: script.to_string(),
            }];
        };
        if commands.len() == 1 {
            // If we reduced to a single command, attribute the full original script
            // for clearer UX in file-reading and listing scenarios, or when there were
            // no connectors in the original script. For pipeline commands (e.g.
            // `rg --files | sed -n`), keep only the primary command.
            let had_connectors = had_multiple_commands;
            commands = commands
                .into_iter()
                .map(|pc| match pc {
                    ParsedCommand::Read { name, cmd, path } => {
                        if had_connectors {
                            if has_pipe && has_sed_n {
                                ParsedCommand::Read {
                                    cmd: script.to_string(),
                                    name,
                                    path,
                                }
                            } else {
                                ParsedCommand::Read { cmd, name, path }
                            }
                        } else {
                            ParsedCommand::Read {
                                cmd: single_command_text.clone(),
                                name,
                                path,
                            }
                        }
                    }
                    ParsedCommand::ListFiles { path, cmd, .. } => {
                        if had_connectors {
                            ParsedCommand::ListFiles { cmd, path }
                        } else {
                            ParsedCommand::ListFiles {
                                cmd: single_command_text.clone(),
                                path,
                            }
                        }
                    }
                    ParsedCommand::Search {
                        query, path, cmd, ..
                    } => {
                        if had_connectors {
                            ParsedCommand::Search { cmd, query, path }
                        } else {
                            ParsedCommand::Search {
                                cmd: single_command_text.clone(),
                                query,
                                path,
                            }
                        }
                    }
                    other => other,
                })
                .collect();
        }
        return commands;
    }
    vec![ParsedCommand::Unknown {
        cmd: script.to_string(),
    }]
}

fn is_abs_like(path: &str) -> bool {
    if std::path::Path::new(path).is_absolute() {
        return true;
    }
    let mut chars = path.chars();
    match (chars.next(), chars.next(), chars.next()) {
        // Windows drive path like C:\
        (Some(d), Some(':'), Some('\\')) if d.is_ascii_alphabetic() => return true,
        // UNC path like \\server\share
        (Some('\\'), Some('\\'), _) => return true,
        _ => {}
    }
    false
}

fn push_summary_path(base: &mut PathBuf, path: &str) {
    if is_abs_like(path) {
        base.clear();
    }
    if base.as_os_str().is_empty() {
        *base = PathBuf::from(path);
    } else {
        base.push(path);
    }
}
