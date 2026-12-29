//! Owns decoding of a Python invocation.

use super::option_words;
use crate::launch::ScriptCode;

const PYTEST_VALUE_OPTIONS: &[&str] = &[
    "-k", "-m", "-c", "-o", "-p", "-r", "-n", "-W", "--config-file", "--override-ini", "--confcutdir",
    "--rootdir", "--basetemp", "--ignore", "--ignore-glob", "--deselect", "--import-mode",
    "--tb", "--capture", "--color", "--code-highlight", "--junitxml", "--junit-xml",
    "--junitprefix", "--junit-prefix", "--log-level", "--log-format", "--log-date-format",
    "--log-cli-level", "--log-cli-format", "--log-cli-date-format", "--log-file",
    "--log-file-mode", "--log-file-level", "--log-file-format", "--log-file-date-format",
    "--log-auto-indent", "--assert", "--durations", "--durations-min", "--maxfail",
];

/// The words of a pytest command line up to `--`, each option beside its value.
pub fn pytest_words(args: &[String]) -> impl Iterator<Item = (&str, Option<&str>)> {
    let options = args.split(|arg| arg == "--").next().unwrap_or_default();
    option_words(options, |flag| PYTEST_VALUE_OPTIONS.contains(&flag))
}

/// The module that `-m` names, and the module's own arguments.
pub fn python_module(args: &[String]) -> Option<(&str, &[String])> {
    match python_start(args)? {
        (ScriptCode::Module(module), tail) => Some((module, tail)),
        _ => None,
    }
}

pub(in crate::launch) fn python_script(args: &[String]) -> Option<ScriptCode<'_>> {
    Some(python_start(args)?.0)
}

/// Whether Python takes its program from standard input: behind its options stands a dash or nothing.
pub(in crate::launch) fn python_reads_input(args: &[String]) -> bool {
    let informs = |arg: &String| arg.starts_with("--") || matches!(arg.as_str(), "-V" | "-VV" | "-h" | "-0" | "-0p" | "-");
    python_start(args).is_none() && args.iter().find(|arg| informs(arg)).is_none_or(|arg| arg == "-")
}

/// What Python starts, and the arguments of that.
pub(in crate::launch) fn python_start(args: &[String]) -> Option<(ScriptCode<'_>, &[String])> {
    let mut index = 0;
    loop {
        let arg = args.get(index)?;
        index += 1;
        let Some(flags) = arg.strip_prefix('-') else {
            return Some((ScriptCode::File(arg), &args[index..]));
        };
        if let Some(long) = flags.strip_prefix('-') {
            // `--` ends the options, and the others only print.
            index += usize::from(!long.strip_prefix("check-hash-based-pycs")?.starts_with('='));
            continue;
        }
        // The Windows launcher takes a selector such as `-3.12` before Python's own options.
        if flags.starts_with(|first: char| first.is_ascii_digit()) || flags.starts_with("V:") {
            continue;
        }
        // The first of these takes the rest of the word, or else the next word, as its value.
        let Some(at) = flags.find(['c', 'm', 'W', 'X']) else {
            // A lone dash reads the program from standard input.
            if flags.is_empty() { return None } else { continue }
        };
        let mut value = &flags[at + 1..];
        if value.is_empty() {
            value = args.get(index)?;
            index += 1;
        }
        match flags.as_bytes()[at] {
            b'm' => return Some((ScriptCode::Module(value), &args[index..])),
            b'c' => return Some((ScriptCode::Inline(value), &args[index..])),
            _ => {}
        }
    }
}

pub fn is_python_launcher(binary: &str) -> bool {
    matches!(binary, "py" | "python")
        || binary.strip_prefix("python").is_some_and(|version| {
            version.starts_with(|first: char| first.is_ascii_digit())
                && version.chars().all(|character| character.is_ascii_digit() || character == '.')
        })
}
