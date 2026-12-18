use crate::bash::parse_shell_lc_plain_commands;
use std::collections::HashMap;
use std::path::Path;
use crate::command_safety::is_dangerous_command::executable_name_lookup_key;
use crate::command_safety::is_dangerous_command::find_git_subcommand_in_args;

use crate::command_safety::windows_safe_commands::is_safe_command_windows;

use crate::command_safety::windows_safe_commands::is_safe_powershell_words as is_safe_powershell_words_windows;

pub fn is_known_safe_command(command: &[String]) -> bool {
    {
        if is_safe_command_windows(command) {
            return true;
        }
    }

    if is_safe_to_call_with_exec(command) {
        return true;
    }

    // Support `bash -lc "..."` where the script consists solely of one or
    // more "plain" commands (only bare words / quoted strings) combined with
    // a conservative allow‑list of shell operators that themselves do not
    // introduce side effects ( "&&", "||", ";", and "|" ). If every
    // individual command in the script is itself a known‑safe command, then
    // the composite expression is considered safe.
    if let Some(all_commands) = parse_shell_lc_plain_commands(command)
        && !all_commands.is_empty()
        && all_commands
            .iter()
            .all(|cmd| is_safe_to_call_with_exec(cmd))
    {
        return true;
    }
    false
}

/// Returns whether an exact, already-tokenized argv is known safe without
/// interpreting a shell-looking executable as an owned shell wrapper.
pub fn is_known_safe_direct_argv(command: &[String]) -> bool {
    is_safe_to_call_with_exec(command)
}

/// Readonly admission requires live executable identity, not just a safe basename.
/// The syntax-only entrypoints remain conservative for explicit paths.
pub fn is_known_safe_direct_argv_in_state(
    command: &[String],
    cwd: &Path,
    env: &HashMap<String, String>,
) -> bool {
    proven_safe_direct_argv_in_state(command, cwd, env).is_some()
}

/// Re-prove immediately before launch and pin the executable, preserving all
/// operands. Policy matching must continue to use the original outer argv.
pub fn proven_safe_direct_argv_in_state(
    command: &[String],
    cwd: &Path,
    env: &HashMap<String, String>,
) -> Option<Vec<String>> {
    let (executable, args) = command.split_first()?;
    let resolved = crate::powershell::trusted_native_executable_matching(
        executable,
        cwd,
        env,
        |filename| is_safe_executable_with_args(filename, args),
    )?;
    let mut pinned = Vec::with_capacity(command.len());
    pinned.push(resolved.to_str()?.to_owned());
    pinned.extend_from_slice(args);
    Some(pinned)
}

pub fn is_safe_powershell_words_in_state(
    command: &[String],
    cwd: &Path,
    env: &HashMap<String, String>,
) -> bool {
    // Builtins/aliases are established by the restricted, no-profile AST parser.
    // Native utilities and explicit paths still need executable provenance.
    let native = command.first().is_some_and(|name| {
        !is_bare_executable(name)
            || matches!(executable_name_lookup_key(name).as_deref(), Some("git" | "rg" | "findstr"))
            || is_exact_version_probe(command)
    });
    if native {
        is_known_safe_direct_argv_in_state(command, cwd, env)
            || command.first().is_some_and(|name| {
                executable_name_lookup_key(name).as_deref() == Some("findstr")
                    && crate::powershell::trusted_native_executable(name, cwd, env).is_some()
            })
    } else {
        is_safe_powershell_words(command)
    }
}

pub fn is_known_safe_command_in_state(
    command: &[String],
    cwd: &Path,
    env: &HashMap<String, String>,
) -> bool {
    if let Some(commands) =
        crate::powershell::parse_noprofile_powershell_command_into_plain_commands_in_state(
            command, cwd, env,
        )
    {
        return !commands.is_empty()
            && commands
                .iter()
                .all(|words| is_safe_powershell_words_in_state(words, cwd, env));
    }
    if let Some(commands) = parse_shell_lc_plain_commands(command) {
        return command.first().is_some_and(|shell| {
            crate::powershell::trusted_native_executable(shell, cwd, env).is_some()
        }) && !commands.is_empty()
            && commands.iter().all(|words| is_known_safe_direct_argv_in_state(words, cwd, env));
    }
    is_known_safe_direct_argv_in_state(command, cwd, env)
}

fn is_bare_executable(executable: &str) -> bool {
    !executable.is_empty() && !executable.contains(['/', '\\', ':'])
}

/// Returns whether words from the restricted PowerShell AST parser are read-only
/// enough to be auto-approved. Raw script tokens do not satisfy this precondition.
pub fn is_safe_powershell_words(command: &[String]) -> bool {
    is_safe_powershell_words_windows(command)
}

fn is_safe_to_call_with_exec(command: &[String]) -> bool {
    command
        .split_first()
        .is_some_and(|(executable, args)| is_safe_executable_with_args(executable, args))
}

fn is_safe_executable_with_args(cmd0: &str, args: &[String]) -> bool {
    if !is_bare_executable(cmd0) {
        return false;
    }

    let key = executable_name_lookup_key(cmd0);
    if let ([flag], Some(executable)) = (args, key.as_deref())
        && is_version_switch(executable, flag)
    {
        return true;
    }

    match key.as_deref() {
        #[rustfmt::skip]
        Some(
            "cat" |
            "cd" |
            "cut" |
            "echo" |
            "expr" |
            "false" |
            "grep" |
            "head" |
            "id" |
            "ls" |
            "nl" |
            "paste" |
            "pwd" |
            "rev" |
            "seq" |
            "stat" |
            "tail" |
            "tr" |
            "true" |
            "uname" |
            "wc" |
            "which" |
            "whoami") => {
            true
        },

        Some("base64") => {
            const UNSAFE_BASE64_OPTIONS: &[&str] = &["-o", "--output"];

            !proven_option_prefix(args, |arg| {
                matches!(arg, "-d" | "-D" | "--decode" | "--ignore-garbage")
            })
            .iter()
            .any(|arg| {
                UNSAFE_BASE64_OPTIONS.contains(&arg.as_str())
                    || arg.starts_with("--output=")
                    || (arg.starts_with("-o") && arg != "-o")
            })
        }

        Some("find") => {
            // Certain options to `find` can delete files, write to files, or
            // execute arbitrary commands, so we cannot auto-approve the
            // invocation of `find` in such cases.
            #[rustfmt::skip]
            const UNSAFE_FIND_OPTIONS: &[&str] = &[
                // Options that can execute arbitrary commands.
                "-exec", "-execdir", "-ok", "-okdir",
                // Option that deletes matching files.
                "-delete",
                // Options that write pathnames to a file.
                "-fls", "-fprint", "-fprint0", "-fprintf",
            ];

            !args.iter().any(|arg| UNSAFE_FIND_OPTIONS.contains(&arg.as_str()))
        }

        // Ripgrep
        Some("rg") => safe_ripgrep_args(args),

        // Git
        Some("git") => safe_git_args(args),

        // Special-case `sed -n {N|M,N}p`
        Some("sed")
            if {
                args.len() <= 3
                    && args.first().map(String::as_str) == Some("-n")
                    && is_valid_sed_n_arg(args.get(1).map(String::as_str))
                    && args
                        .get(2)
                        .is_none_or(|arg| !arg.starts_with('-') || arg == "-")
            } =>
        {
            true
        }

        // ── anything else ─────────────────────────────────────────────────
        _ => false,
    }
}

/// Validates that this is a `sed -n 123,123p` command.
pub(crate) fn is_valid_sed_n_arg(arg: Option<&str>) -> bool {
    let s = match arg {
        Some(s) => s,
        None => return false,
    };
    let core = match s.strip_suffix('p') {
        Some(rest) => rest,
        None => return false,
    };
    let parts: Vec<&str> = core.split(',').collect();
    match parts.as_slice() {
        [num] => !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()),
        [a, b] => {
            !a.is_empty()
                && !b.is_empty()
                && a.chars().all(|c| c.is_ascii_digit())
                && b.chars().all(|c| c.is_ascii_digit())
        }
        _ => false,
    }
}

/// Inspect native options with their case-sensitive spelling and short-option values.
pub(crate) fn is_safe_ripgrep(words: &[String]) -> bool {
    words
        .split_first()
        .is_none_or(|(_, args)| safe_ripgrep_args(args))
}

fn safe_ripgrep_args(args: &[String]) -> bool {
    // Require the configuration guard in the first option position: no
    // preceding switch can consume it as its value.
    let Some((guard, args)) = args.split_first() else {
        return false;
    };
    guard == "--no-config" && ripgrep_options_without_transforms(args)
}

/// Exit-status attribution only, never launch admission. The caller must
/// independently rule out configuration in the effective child environment.
pub fn plain_rg_status_candidate(argv: &[String]) -> bool {
    argv.split_first().is_some_and(|(program, args)| {
        is_bare_executable(program)
            && executable_name_lookup_key(program).as_deref() == Some("rg")
            && ripgrep_options_without_transforms(args)
    })
}

fn ripgrep_options_without_transforms(args: &[String]) -> bool {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        if let Some(long) = arg.strip_prefix("--") {
            let (name, inline) = long
                .split_once('=')
                .map_or((long, false), |(name, _)| (name, true));
            if matches!(name, "pre" | "hostname-bin" | "search-zip") {
                return false;
            }
            if !inline
                && matches!(
                    name,
                    "after-context"
                        | "before-context"
                        | "context"
                        | "context-separator"
                        | "encoding"
                        | "engine"
                        | "field-context-separator"
                        | "field-match-separator"
                        | "file"
                        | "glob"
                        | "iglob"
                        | "ignore-file"
                        | "max-columns"
                        | "max-count"
                        | "max-depth"
                        | "max-filesize"
                        | "path-separator"
                        | "pre-glob"
                        | "regexp"
                        | "replace"
                        | "sort"
                        | "sortr"
                        | "threads"
                        | "type"
                        | "type-not"
                        | "type-add"
                        | "type-clear"
                        | "colors"
                        | "color"
                        | "hyperlink-format"
                        | "dfa-size-limit"
                        | "regex-size-limit"
                )
            {
                args.next();
            }
        } else if let Some(short) = arg.strip_prefix('-') {
            let mut flags = short.chars().peekable();
            while let Some(flag) = flags.next() {
                if flag == 'z' {
                    return false;
                }
                if matches!(
                    flag,
                    'A' | 'B' | 'C' | 'E' | 'M' | 'e' | 'f' | 'g' | 'j' | 'm' | 'r' | 't' | 'T'
                ) {
                    if flags.peek().is_none() {
                        args.next();
                    }
                    break;
                }
            }
        }
    }
    true
}

pub(crate) fn is_safe_git_command(command: &[String]) -> bool {
    command
        .split_first()
        .is_some_and(|(_, args)| safe_git_args(args))
}

fn safe_git_args(args: &[String]) -> bool {
    let Some((subcommand_idx, subcommand)) =
        find_git_subcommand_in_args(args, &["diff", "branch", "status"])
    else {
        return false;
    };

    let global_args = &args[..subcommand_idx];
    let Some(global) = GitSafetyOptions::parse(global_args) else {
        return false;
    };
    if !global.no_pager {
        return false;
    }

    let subcommand_args = &args[subcommand_idx + 1..];

    match subcommand {
        // log/show can invoke configured signature verifiers through defaults,
        // pretty formats, and abbreviated flags. They require normal approval.
        "diff" => {
            global.fsmonitor_disabled
                && global.auto_refresh_disabled
                && git_diff_disables_helpers(subcommand_args)
        }
        "branch" => {
            git_branch_is_read_only(subcommand_args)
        }
        "status" => {
            global.no_optional_locks && global.fsmonitor_disabled
        }
        other => {
            debug_assert!(false, "unexpected git subcommand from matcher: {other}");
            false
        }
    }
}

/// Recognizes version-only probes for development tools whose documented
/// version switch cannot execute a project task or consume another operand.
/// Keeping this exact (two argv values, one admitted switch) is intentional:
/// options such as Cargo's `--list` and package-manager subcommands can execute
/// project-controlled code even when they look informational.
pub(crate) fn is_exact_version_probe(command: &[String]) -> bool {
    let [executable, flag] = command else {
        return false;
    };
    if !is_bare_executable(executable) {
        return false;
    }
    let Some(executable) = executable_name_lookup_key(executable) else {
        return false;
    };

    is_version_switch(&executable, flag)
}

fn is_version_switch(executable: &str, flag: &str) -> bool {
    match executable {
        "cargo" => matches!(flag, "--version" | "-V"),
        "rustc" => matches!(flag, "--version" | "-V" | "-vV"),
        // Package managers may execute delegated project code or Node preloads
        // before handling even a version-only invocation.
        "node" => matches!(flag, "--version" | "-v"),
        "python" | "python3" | "py" => matches!(flag, "--version" | "-V"),
        "rg" | "fd" | "jq" | "yq" | "delta" | "ast-grep" | "sg" | "just" | "rustfmt"
        | "cargo-clippy" | "taplo" | "dprint" | "hyperfine" | "tokei" => flag == "--version",
        _ => false,
    }
}

#[derive(Default)]
struct GitSafetyOptions {
    no_optional_locks: bool,
    no_pager: bool,
    fsmonitor_disabled: bool,
    auto_refresh_disabled: bool,
}

impl GitSafetyOptions {
    fn parse(args: &[String]) -> Option<Self> {
        let mut parsed = Self::default();
        let mut args = args.iter().map(String::as_str);
        while let Some(arg) = args.next() {
            match arg {
                "--no-optional-locks" => parsed.no_optional_locks = true,
                "--no-pager" | "-P" => parsed.no_pager = true,
                "-c" => parsed.set_config(args.next()?)?,
                inline if inline.starts_with("-c") => parsed.set_config(&inline[2..])?,
                _ => return None,
            }
        }
        Some(parsed)
    }

    fn set_config(&mut self, config: &str) -> Option<()> {
        match config {
            "core.fsmonitor=false" => self.fsmonitor_disabled = true,
            "diff.autoRefreshIndex=false" => self.auto_refresh_disabled = true,
            _ => return None,
        }
        Some(())
    }
}

fn git_diff_disables_helpers(args: &[String]) -> bool {
    let (mut no_ext_diff, mut no_textconv) = (false, false);
    for arg in args.iter().map(String::as_str) {
        match arg {
            "--" => break,
            "--no-ext-diff" => no_ext_diff = true,
            "--no-textconv" => no_textconv = true,
            "--cached" | "--staged" | "--stat" | "--name-only" | "--name-status"
            | "--patch" | "-p" | "--numstat" | "--shortstat" | "--summary" => {}
            arg if !arg.starts_with('-') => {}
            // The arity of other options is unproven. In particular a
            // disabling flag could be the value of the preceding option.
            _ => return false,
        }
    }
    no_ext_diff && no_textconv
}

// Treat `git branch` as safe only when the arguments clearly indicate
// a read-only query, not a branch mutation (create/rename/delete).
fn git_branch_is_read_only(branch_args: &[String]) -> bool {
    if branch_args.is_empty() {
        // `git branch` with no additional args lists branches.
        return true;
    }

    let mut saw_read_only_flag = false;
    for arg in branch_args.iter().map(String::as_str) {
        match arg {
            "--list" | "-l" | "--show-current" | "-a" | "--all" | "-r" | "--remotes" | "-v"
            | "-vv" | "--verbose" => {
                saw_read_only_flag = true;
            }
            _ if arg.starts_with("--format=") => {
                saw_read_only_flag = true;
            }
            _ => {
                // Any other flag or positional argument may create, rename, or delete branches.
                return false;
            }
        }
    }

    saw_read_only_flag
}

/// Honor a separator only when no preceding switch could have consumed it
/// as a value. Unknown option arities retain the conservative scan.
fn proven_option_prefix(args: &[String], no_detached_value: impl Fn(&str) -> bool) -> &[String] {
    for (index, arg) in args.iter().enumerate() {
        if arg == "--" {
            return &args[..index];
        }
        if arg.starts_with('-') && arg != "-" && !no_detached_value(arg) {
            break;
        }
    }
    args
}

// (bash parsing helpers implemented in crate::bash)

/* ----------------------------------------------------------
Example
---------------------------------------------------------- */

