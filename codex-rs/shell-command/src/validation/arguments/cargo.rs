//! Owns decoding of a Cargo invocation.

/// Cargo accepts joined short values and clusters of switches before them.
/// Do not search inside a value (for example, a package name starting with m).
pub fn cargo_option(arg: &str) -> (&str, Option<&str>) {
    if let Some(short) = arg.strip_prefix('-') {
        let short = short.trim_start_matches(['v', 'q', 'r', 'n', 'l']);
        for key in ["-m", "-C", "-p", "-F", "-j", "-Z"] {
            if let Some(value) = short.strip_prefix(&key[1..]) {
                let inline = (!value.is_empty()).then(|| value.strip_prefix('=').unwrap_or(value));
                return (if key == "-m" { "--manifest-path" } else { key }, inline);
            }
        }
    }
    arg.split_once('=').map_or((arg, None), |(key, value)| (key, Some(value)))
}

/// These commands use clap's trailing_var_arg: once the first positional
/// appears, even --help and --target-dir are delegated, with or without `--`.
pub fn cargo_option_args(args: &[String], subcommand: usize) -> &[String] {
    let end = args.iter().position(|arg| arg == "--").unwrap_or(args.len());
    let args = &args[..end];
    if !matches!(args.get(subcommand).map(String::as_str), Some("run" | "r" | "rustc" | "rustdoc")) {
        return args;
    }
    let mut index = subcommand + 1;
    while let Some(arg) = args.get(index) {
        if !arg.starts_with('-') || arg == "-" {
            return &args[..index];
        }
        let (key, inline) = cargo_option(arg);
        index += if inline.is_none() && matches!(
            key,
            "--config" | "--color" | "-Z" | "--manifest-path" | "--target-dir" | "--target"
                | "--profile" | "--message-format" | "-p" | "--package" | "-j" | "--jobs"
                | "-F" | "--features" | "--bin" | "--example" | "--test" | "--bench"
                | "--print" | "--crate-type" | "--output-format"
        ) { 2 } else { 1 };
    }
    args
}

pub(in crate::validation) fn cargo_subcommand_index(args: &[String]) -> Result<Option<usize>, ()> {
    let (subcommand, _) = cargo_global_arguments(args)?;
    if let Some(index) = subcommand
        && cargo_option_args(args, index).iter()
            .any(|argument| matches!(argument.as_str(), "--help" | "-h"))
    {
        return Ok(None);
    }
    Ok(subcommand)
}

/// Cargo's own options that take a value and may stand before the subcommand.
pub fn cargo_global_option_takes_value(flag: &str) -> bool {
    matches!(flag, "--color" | "--config" | "-Z" | "-C")
}

fn cargo_global_arguments(args: &[String]) -> Result<(Option<usize>, bool), ()> {
    let mut index = 0;
    let mut changes_directory = false;
    while let Some(argument) = args.get(index) {
        if matches!(argument.as_str(), "--version" | "-V" | "--list" | "--help" | "-h") {
            return Ok((None, changes_directory));
        }
        if matches!(
            argument.as_str(),
            "--locked" | "--offline" | "--frozen" | "--quiet" | "-q" | "--verbose" | "-v"
        ) || argument.starts_with('+') && argument.len() > 1
            || argument.starts_with('-')
                && argument.len() > 2
                && argument[1..].chars().all(|flag| flag == 'v')
        {
            index += 1;
            continue;
        }
        // Global -v/-q can precede an option that consumes the rest of
        // the cluster. Never mistake that option's value for a subcommand.
        let (flag, inline) = cargo_option(argument);
        if cargo_global_option_takes_value(flag) {
            if inline.is_none() && args.get(index + 1).is_none() {
                return Err(());
            }
            changes_directory |= flag == "-C";
            index += if inline.is_some() { 1 } else { 2 };
            continue;
        }
        if argument.starts_with('-') {
            return Err(());
        }
        return Ok((Some(index), changes_directory));
    }
    Ok((None, changes_directory))
}

pub(in crate::validation) fn cargo_uses_caller_cwd(args: &[String]) -> bool {
    matches!(cargo_global_arguments(args), Ok((_, false)))
}
