//! Owns separating a program's options from its operands.

#[derive(Clone, Copy)]
pub(super) enum UtilityArg<'a> {
    Operand(&'a str),
    Short(char, Option<&'a str>),
    Long(&'a str, Option<&'a str>),
}

// Decode GNU-style option operands, including value-taking options in short
// clusters. Optional long values may be attached with '=' but do not consume
// a separate operand; list only required values in long_values.
pub(super) fn utility_args<'a>(
    args: &'a [String],
    short_values: &str,
    long_values: &[&str],
) -> Option<Vec<UtilityArg<'a>>> {
    let mut parsed = Vec::new();
    let mut args = args.iter().map(String::as_str);
    while let Some(arg) = args.next() {
        if arg == "--" {
            parsed.extend(args.map(UtilityArg::Operand));
            break;
        }
        if let Some(long) = arg.strip_prefix("--") {
            let (name, value) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None if long_values.contains(&long) => (long, Some(args.next()?)),
                None => (long, None),
            };
            parsed.push(UtilityArg::Long(name, value));
        } else if let Some(short) = arg.strip_prefix('-').filter(|s| !s.is_empty()) {
            for (offset, flag) in short.char_indices() {
                let value = if short_values.contains(flag) {
                    let attached = &short[offset + flag.len_utf8()..];
                    Some(if attached.is_empty() {
                        args.next()?
                    } else {
                        attached
                    })
                } else {
                    None
                };
                parsed.push(UtilityArg::Short(flag, value));
                if value.is_some() {
                    break;
                }
            }
        } else {
            parsed.push(UtilityArg::Operand(arg));
        }
    }
    Some(parsed)
}

pub(super) fn single_non_flag_operand<'a>(args: &'a [String], flags_with_vals: &[&str]) -> Option<&'a str> {
    let mut operands = positional_operands(args, flags_with_vals).into_iter();
    let first = operands.next()?;
    if operands.next().is_some() {
        return None;
    }
    Some(first.as_str())
}

pub(super) fn positional_operands<'a>(args: &'a [String], flags_with_vals: &[&str]) -> Vec<&'a String> {
    let mut out = Vec::new();
    let mut after_double_dash = false;
    let mut skip_next = false;
    for (i, arg) in args.iter().enumerate() {
        if skip_next {
            skip_next = false;
            continue;
        }
        if after_double_dash {
            out.push(arg);
            continue;
        }
        if arg == "--" {
            after_double_dash = true;
            continue;
        }
        if arg.starts_with("--") && arg.contains('=') {
            continue;
        }
        if flags_with_vals.contains(&arg.as_str()) {
            if i + 1 < args.len() {
                skip_next = true;
            }
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        out.push(arg);
    }
    out
}

pub(super) fn has_effectful_option(args: &[String], short: char, long: &[&str], value_options: &[&str]) -> bool {
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        if arg == "--" { break; }
        let flag = arg.split_once('=').map_or(arg.as_str(), |(flag, _)| flag);
        if long.contains(&flag) { return true; }
        if value_options.contains(&arg.as_str()) { index += 2; continue; }
        if arg.starts_with('-') && !arg.starts_with("--") {
            for ch in arg[1..].chars() {
                if ch == short { return true; }
                if value_options.iter().any(|value| value.len() == 2 && value.ends_with(ch)) { break; }
            }
        }
        index += 1;
    }
    false
}
