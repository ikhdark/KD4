//! Git argv syntax. Recognizing a subcommand does not authorize it.
use crate::command_safety::is_dangerous_command::executable_name_lookup_key;

pub fn is_git_program(program: &str) -> bool {
    executable_name_lookup_key(program).as_deref() == Some("git")
}

#[derive(Clone, Copy, Debug)]
pub enum GlobalOption<'a> {
    NoPager,
    NoOptionalLocks,
    Config(&'a str),
    ConfigEnv(&'a str),
    /// A known value-taking option other than configuration, by name.
    Value(&'a str),
    Unknown,
}

/// Return the first positional token and its index relative to `args` (no argv[0]).
/// The caller sees each global's exact spelling and parsed role in order. A
/// rejected global or missing value ends the scan; never search positional data.
pub fn subcommand<'a>(
    args: &'a [String],
    mut accept: impl FnMut(&'a str, GlobalOption<'a>) -> bool,
) -> Option<(usize, &'a str)> {
    let mut args = args.iter().map(String::as_str).enumerate();
    while let Some((index, token)) = args.next() {
        if !token.starts_with('-') {
            return Some((index, token));
        }
        let (name, inline) = if token.starts_with("-c") || token.starts_with("-C") {
            (&token[..2], (token.len() > 2).then_some(&token[2..]))
        } else if let Some((name, value)) = token.split_once('=') {
            (name, Some(value))
        } else {
            (token, None)
        };
        let mut value = || inline.or_else(|| args.next().map(|(_, arg)| arg));
        let global = match name {
            "-c" => GlobalOption::Config(value()?),
            "--config-env" => GlobalOption::ConfigEnv(value()?),
            "-C" | "--exec-path" | "--git-dir" | "--namespace" | "--super-prefix" | "--work-tree" => {
                value()?;
                GlobalOption::Value(name)
            }
            "--no-pager" | "-P" if inline.is_none() => GlobalOption::NoPager,
            "--no-optional-locks" if inline.is_none() => GlobalOption::NoOptionalLocks,
            _ => GlobalOption::Unknown,
        };
        if !accept(token, global) {
            return None;
        }
    }
    None
}
