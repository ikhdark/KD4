//! Owns decoding of a Python invocation.

use super::option_flags;

pub(in crate::validation) fn pytest_args<'a>(binary: &str, args: &'a [String]) -> Option<&'a [String]> {
    if binary == "pytest" {
        Some(args)
    } else if is_python_launcher(binary) {
        let (module, tail) = python_module(args)?;
        (module == "pytest").then_some(tail)
    } else {
        None
    }
}

pub(in crate::validation) fn pytest_options(args: &[String]) -> Vec<&str> {
    let options = args.split(|arg| arg == "--").next().unwrap_or_default();
    option_flags(options, &[
        "-k", "-m", "-c", "-o", "-p", "-r", "-W", "--config-file", "--override-ini", "--confcutdir",
        "--rootdir", "--basetemp", "--ignore", "--ignore-glob", "--deselect", "--import-mode",
        "--tb", "--capture", "--color", "--code-highlight", "--junitxml", "--junit-xml",
        "--junitprefix", "--junit-prefix", "--log-level", "--log-format", "--log-date-format",
        "--log-cli-level", "--log-cli-format", "--log-cli-date-format", "--log-file",
        "--log-file-mode", "--log-file-level", "--log-file-format", "--log-file-date-format",
        "--log-auto-indent", "--assert", "--durations", "--durations-min", "--maxfail",
    ])
}

pub(in crate::validation) fn pytest_info_only(flags: &[&str]) -> bool {
    flags.iter().any(|flag| matches!(*flag, "--help" | "-h" | "--version" | "-V"))
}

pub(in crate::validation) fn unittest_info_only(args: &[String]) -> bool {
    args.iter().take_while(|arg| arg.as_str() != "--")
        .any(|arg| matches!(arg.as_str(), "--help" | "-h" | "--version"))
}

/// Resolve only an interpreter's actual script operand, never `-c` program data.
pub fn python_script_index(args: &[String]) -> Option<usize> {
    match decode_python_invocation(args)?.operand? {
        PythonOperand::Script(index) => Some(index),
        _ => None,
    }
}

/// Decode the module and its own arguments using the same interpreter grammar
/// as script, inline-code, interaction and compiler-input classification.
pub fn python_module(args: &[String]) -> Option<(&str, &[String])> {
    match decode_python_invocation(args)?.operand? {
        PythonOperand::Module(name, tail) => Some((name, tail)),
        _ => None,
    }
}

enum PythonOperand<'a> {
    Module(&'a str, &'a [String]),
    Code(&'a str),
    Script(usize),
    Stdin,
}

struct PythonInvocation<'a> {
    operand: Option<PythonOperand<'a>>,
    interactive: bool,
}

fn decode_python_invocation(args: &[String]) -> Option<PythonInvocation<'_>> {
    let mut index = 0;
    let mut interactive = false;
    while let Some(arg) = args.get(index) {
        let operand = if arg == "--" {
            args.get(index + 1).map(|value| {
                if value == "-" {
                PythonOperand::Stdin
            } else {
                PythonOperand::Script(index + 1)
            }
            })
        } else if arg == "-" {
            Some(PythonOperand::Stdin)
        } else if !arg.starts_with('-') {
            Some(PythonOperand::Script(index))
        } else {
            None
        };
        if operand.is_some() || arg == "--" {
            return Some(PythonInvocation { operand, interactive,
            });
        }
        // Windows py selectors precede the interpreter's options. Recognizing
        // these conservatively cannot grant an opaque child compilation proof.
        if arg.strip_prefix('-').is_some_and(|value| {
            value.starts_with(|ch: char| ch.is_ascii_digit())
                && value.chars().all(|ch| ch.is_ascii_digit() || matches!(ch, '.' | '-'))
        })
            || arg.strip_prefix("-V:").is_some_and(|value| !value.is_empty())
        {
            index += 1;
            continue;
        }
        if arg == "--check-hash-based-pycs" {
            args.get(index + 1)?;
            index += 2;
            continue;
        }
        if arg.starts_with("--check-hash-based-pycs=") {
            index += 1;
            continue;
        }
        let flags = arg.strip_prefix('-').filter(|value| !value.is_empty())?;
        let mut consumed_value = false;
        for (offset, flag) in flags.char_indices() {
            if matches!(flag, 'c' | 'm' | 'W' | 'X') {
                let inline = &flags[offset + flag.len_utf8()..];
                let (value, tail) = if inline.is_empty() {
                    (args.get(index + 1)?.as_str(), index + 2)
                } else {
                    (inline, index + 1)
                };
                if matches!(flag, 'c' | 'm') {
                    let operand = if flag == 'c' { PythonOperand::Code(value) }
                        else { PythonOperand::Module(value, &args[tail..]) };
                    return Some(PythonInvocation { operand: Some(operand), interactive,
                    });
                }
                index = tail;
                consumed_value = true;
                break;
            }
            if !"bBdEiIOPqsSuvx".contains(flag) { return None; }
            interactive |= flag == 'i';
        }
        if !consumed_value { index += 1; }
    }
    Some(PythonInvocation { operand: None, interactive,
    })
}

pub(in crate::validation) fn python_inline_code(args: &[String]) -> Option<&str> {
    match decode_python_invocation(args)?.operand? {
        PythonOperand::Code(code) => Some(code),
        _ => None,
    }
}

pub(in crate::validation) fn python_interactive(args: &[String]) -> bool {
    decode_python_invocation(args).is_some_and(|invocation| invocation.interactive)
}

pub fn is_python_launcher(binary: &str) -> bool {
    if matches!(binary, "py" | "python") {
        return true;
    }

    binary.strip_prefix("python").is_some_and(|version| {
        !version.is_empty()
            && version
                .chars()
                .all(|character| character.is_ascii_digit() || character == '.')
            && version.chars().any(|character| character.is_ascii_digit())
    })
}
