use crate::bash::parse_shell_lc_plain_commands;
use std::path::Path;

#[path = "windows_dangerous_commands.rs"]
mod windows_dangerous_commands;

pub fn command_might_be_dangerous(command: &[String]) -> bool {
    {
        if windows_dangerous_commands::is_dangerous_command_windows(command) {
            return true;
        }
    }

    if is_dangerous_to_call_with_exec(command) {
        return true;
    }

    // Support `bash -lc "<script>"` where the any part of the script might contain a dangerous command.
    if let Some(all_commands) = parse_shell_lc_plain_commands(command)
        && all_commands
            .iter()
            .any(|cmd| is_dangerous_to_call_with_exec(cmd))
    {
        return true;
    }

    false
}

/// Returns whether an exact, already-tokenized argv is known dangerous without
/// interpreting a shell-looking executable as an owned shell wrapper.
pub fn direct_argv_might_be_dangerous(command: &[String]) -> bool {
    windows_dangerous_commands::is_dangerous_direct_argv_windows(command)
        || is_dangerous_to_call_with_exec(command)
}

/// Returns whether already-tokenized PowerShell words should be treated as
/// dangerous by the Windows unmatched-command heuristics.
pub fn is_dangerous_powershell_words(command: &[String]) -> bool {
    windows_dangerous_commands::is_dangerous_powershell_words(command)
}

fn is_git_global_option_with_value(arg: &str) -> bool {
    matches!(
        arg,
        "-C" | "-c"
            | "--config-env"
            | "--exec-path"
            | "--git-dir"
            | "--namespace"
            | "--super-prefix"
            | "--work-tree"
    )
}

fn is_git_global_option_with_inline_value(arg: &str) -> bool {
    matches!(
        arg,
        s if s.starts_with("--config-env=")
            || s.starts_with("--exec-path=")
            || s.starts_with("--git-dir=")
            || s.starts_with("--namespace=")
            || s.starts_with("--super-prefix=")
            || s.starts_with("--work-tree=")
    ) || ((arg.starts_with("-C") || arg.starts_with("-c")) && arg.len() > 2)
}

pub(crate) fn executable_name_lookup_key(raw: &str) -> Option<String> {
    Path::new(raw)
        .file_name()
        .and_then(|name| name.to_str())
        .map(|name| {
            let name = name.to_ascii_lowercase();
            for suffix in [".exe", ".cmd", ".bat", ".com"] {
                if let Some(stripped) = name.strip_suffix(suffix) {
                    return stripped.to_string();
                }
            }
            name
        })
}

/// Find the first matching git subcommand, skipping known global options that
/// may appear before it (e.g., `-C`, `-c`, `--git-dir`).
///
/// Shared with `is_safe_command` to avoid git-global-option bypasses.
pub fn find_git_subcommand<'a>(
    command: &'a [String],
    subcommands: &[&str],
) -> Option<(usize, &'a str)> {
    let cmd0 = command.first().map(String::as_str)?;
    if executable_name_lookup_key(cmd0).as_deref() != Some("git") {
        return None;
    }

    find_git_subcommand_in_args(&command[1..], subcommands)
        .map(|(index, subcommand)| (index + 1, subcommand))
}

pub(super) fn find_git_subcommand_in_args<'a>(
    args: &'a [String],
    subcommands: &[&str],
) -> Option<(usize, &'a str)> {
    let mut skip_next = false;
    for (idx, arg) in args.iter().enumerate() {
        if skip_next {
            skip_next = false;
            continue;
        }

        let arg = arg.as_str();

        if is_git_global_option_with_inline_value(arg) {
            continue;
        }

        if is_git_global_option_with_value(arg) {
            skip_next = true;
            continue;
        }

        if arg == "--" || arg.starts_with('-') {
            continue;
        }

        if subcommands.contains(&arg) {
            return Some((idx, arg));
        }

        // In git, the first non-option token is the subcommand. If it isn't
        // one of the subcommands we're looking for, we must stop scanning to
        // avoid misclassifying later positional args (e.g., branch names).
        return None;
    }

    None
}

fn is_dangerous_to_call_with_exec(mut command: &[String]) -> bool {
    loop {
        match command
            .first()
            .and_then(|executable| executable_name_lookup_key(executable))
            .as_deref()
        {
            Some("rm") => return rm_has_force_option(&command[1..]),
            Some("sudo") => {
                let Some(subcommand) = sudo_subcommand(command) else {
                    return false;
                };
                command = subcommand;
            }
            _ => return false,
        }
    }
}

// The lexical PowerShell fallback considers several possible command starts.
// Compute each suffix once, including bare inner commands reached via sudo.
#[cfg(any(windows, test))]
pub(super) fn any_force_remove_suffix(
    args: &[String],
    is_explicit_executable: impl Fn(&str) -> bool,
) -> bool {
    let mut hazardous = vec![false; args.len()];
    let mut has_force = false;
    for (index, arg) in args.iter().enumerate().rev() {
        hazardous[index] = match executable_name_lookup_key(arg).as_deref() {
            Some("rm") => has_force,
            Some("sudo") => sudo_subcommand(&args[index..])
                .is_some_and(|suffix| hazardous[args.len() - suffix.len()]),
            _ => false,
        };
        if hazardous[index] && is_explicit_executable(arg) {
            return true;
        }
        has_force = arg != "--" && (has_force || rm_force_option(arg));
    }
    false
}

fn rm_has_force_option(args: &[String]) -> bool {
    args.iter().take_while(|arg| *arg != "--").any(|arg| rm_force_option(arg))
}

fn rm_force_option(arg: &str) -> bool {
    matches!(arg, "--f" | "--fo" | "--for" | "--forc" | "--force")
        || (arg.starts_with('-')
            && !arg.starts_with("--")
            && arg.chars().skip(1).any(|flag| flag == 'f'))
}

fn sudo_subcommand(command: &[String]) -> Option<&[String]> {
    let mut index = 1;
    let mut options = true;
    while index < command.len() {
        let arg = command[index].as_str();
        if options && arg == "--" {
            options = false;
            index += 1;
            continue;
        }
        if arg.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty()
                && name.bytes().enumerate().all(|(i, ch)| {
                    ch == b'_' || ch.is_ascii_alphabetic() || (i > 0 && ch.is_ascii_digit())
                })
        }) {
            index += 1;
            continue;
        }
        if !options || arg == "-" || !arg.starts_with('-') {
            return command.get(index..).filter(|rest| !rest.is_empty());
        }

        let takes_separate_value = sudo_short_option_consumes_next(arg)
            || matches!(
                arg,
                "--auth-type"
                    | "--chdir"
                    | "--chroot"
                    | "--close-from"
                    | "--command-timeout"
                    | "--group"
                    | "--host"
                    | "--login-class"
                    | "--prompt"
                    | "--role"
                    | "--type"
                    | "--user"
            );
        index += if takes_separate_value { 2 } else { 1 };
    }
    None
}

fn sudo_short_option_consumes_next(arg: &str) -> bool {
    if !arg.starts_with('-') || arg.starts_with("--") {
        return false;
    }
    let flags: Vec<char> = arg.chars().skip(1).collect();
    for (index, flag) in flags.iter().enumerate() {
        if matches!(
            flag,
            'a' | 'c' | 'C' | 'D' | 'g' | 'h' | 'p' | 'R' | 'r' | 'T' | 't' | 'u'
        ) {
            return index + 1 == flags.len();
        }
    }
    false
}

