//! Owns the file operand of a partial-read command.

use crate::parse_command::formatting_stages::is_small_awk_formatter;
use crate::parse_command::formatting_stages::is_small_sed_formatter;
use crate::parse_command::operand_scan::UtilityArg;
use crate::parse_command::operand_scan::utility_args;

pub(super) fn sed_read_path(tokens: &[String]) -> Option<&str> {
    let (path, formatter) = tokens.split_last()?;
    let formatter = formatter
        .strip_suffix(&["--".to_string()])
        .unwrap_or(formatter);
    (formatter.len() >= 3 && !path.starts_with('-') && is_small_sed_formatter(formatter))
        .then_some(path.as_str())
}

pub(super) fn awk_data_file_operand(tokens: &[String]) -> Option<&str> {
    let (path, formatter) = tokens.split_last()?;
    (!path.starts_with('-') && is_small_awk_formatter(formatter)).then_some(path.as_str())
}

pub(super) fn head_tail_operands<'a>(command: &str, args: &'a [String]) -> Option<(Vec<&'a str>, bool)> {
    let args = match args.split_first() {
        // Traditional leading -NUM means a line count, not a filename.
        Some((first, rest))
            if first.strip_prefix('-').is_some_and(|count| {
                !count.is_empty() && count.chars().all(|ch| ch.is_ascii_digit())
            }) =>
        {
            rest
        }
        _ => args,
    };
    let tail = command == "tail";
    let (short_values, long_values): (&str, &[&str]) = if tail {
        (
            "cns",
            &["bytes", "lines", "max-unchanged-stats", "pid", "sleep-interval"],
        )
    } else {
        ("cn", &["bytes", "lines"])
    };
    let mut operands = Vec::new();
    let mut follows = false;
    for arg in utility_args(args, short_values, long_values)? {
        match arg {
            UtilityArg::Operand(path) => operands.push(path),
            UtilityArg::Short('c' | 'n', Some(count))
            | UtilityArg::Long("bytes" | "lines", Some(count))
                if is_head_tail_count(count) => {}
            UtilityArg::Short('q' | 'v' | 'z', None)
            | UtilityArg::Long("quiet" | "silent" | "verbose" | "zero-terminated", None) => {}
            // These tail options are not stream-only formatters, even without a file.
            UtilityArg::Short('f' | 'F', None) | UtilityArg::Short('s', Some(_)) if tail => {
                follows = true;
            }
            UtilityArg::Long("follow", _)
            | UtilityArg::Long("retry", None)
            | UtilityArg::Long("max-unchanged-stats" | "pid" | "sleep-interval", Some(_))
                if tail => {
                    follows = true;
                }
            _ => return None,
        }
    }
    Some((operands, follows))
}

fn is_head_tail_count(count: &str) -> bool {
    let count = count.strip_prefix(['+', '-']).unwrap_or(count);
    let suffix = count.trim_start_matches(|ch: char| ch.is_ascii_digit());
    if suffix.len() == count.len() {
        return false;
    }
    let unit = suffix
        .strip_suffix("iB")
        .or_else(|| suffix.strip_suffix('B'))
        .unwrap_or(suffix);
    matches!(suffix, "" | "b" | "kB")
        || matches!(unit, "K" | "M" | "G" | "T" | "P" | "E" | "Z" | "Y" | "R" | "Q")
}
