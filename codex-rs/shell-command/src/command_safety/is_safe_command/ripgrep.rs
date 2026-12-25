//! Owns which ripgrep arguments are safe.

use crate::command_safety::is_dangerous_command::executable_name_lookup_key;
use super::is_bare_executable;

/// Names that every reader of a command line takes for ripgrep. A reader that
/// also accepts another name adds it where it asks.
pub const RIPGREP_PROGRAMS: [&str; 2] = ["rg", "rga"];

/// Inspect native options with their case-sensitive spelling and short-option values.
pub(crate) fn is_safe_ripgrep(words: &[String]) -> bool {
    words
        .split_first()
        .is_none_or(|(_, args)| safe_ripgrep_args(args))
}

pub(super) fn safe_ripgrep_args(args: &[String]) -> bool {
    // Require the configuration guard in the first option position: no
    // preceding switch can consume it as its value.
    let Some((guard, args)) = args.split_first() else {
        return false;
    };
    guard == "--no-config" && ripgrep_options_without_transforms(args)
}

/// Exit-status attribution and workspace lease sharing only, never launch
/// admission. Attribution must independently rule out configuration in the
/// effective child environment.
pub fn plain_rg_status_candidate(argv: &[String]) -> bool {
    argv.split_first().is_some_and(|(program, args)| {
        is_bare_executable(program)
            && executable_name_lookup_key(program).as_deref() == Some("rg")
            && ripgrep_options_without_transforms(args)
    })
}

// Keep status attribution, preflight, dependency tracking and display on
// the same operand grammar. Transform admission remains a separate check.
pub(crate) const RG_SHORT_VALUES: &str = "ABCEGMTdefgjmrt";

pub(crate) const RG_LONG_VALUES: &[&str] = &[
    "after-context",
    "before-context",
    "color",
    "colors",
    "context",
    "context-separator",
    "dfa-size-limit",
    "encoding",
    "engine",
    "field-context-separator",
    "field-match-separator",
    "file",
    "generate",
    "glob",
    "glob-not",
    "hostname-bin",
    "hyperlink-format",
    "iglob",
    "ignore-file",
    "in",
    "in0",
    "max-bytes",
    "max-columns",
    "max-count",
    "max-depth",
    "max-filesize",
    "maxdepth",
    "path-separator",
    "pre",
    "pre-glob",
    "regex-size-limit",
    "regexp",
    "replace",
    "sort",
    "sortr",
    "threads",
    "type",
    "type-add",
    "type-clear",
    "type-not",
];

pub fn rg_option_consumes_next(arg: &str) -> bool {
    if let Some(name) = arg.strip_prefix("--") {
        RG_LONG_VALUES.contains(&name)
    } else {
        arg.len() == 2 && arg.starts_with('-') && RG_SHORT_VALUES.contains(&arg[1..])
    }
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
            if !inline && RG_LONG_VALUES.contains(&name) {
                args.next();
            }
        } else if let Some(short) = arg.strip_prefix('-') {
            let mut flags = short.chars().peekable();
            while let Some(flag) = flags.next() {
                if flag == 'z' {
                    return false;
                }
                if RG_SHORT_VALUES.contains(flag) {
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
