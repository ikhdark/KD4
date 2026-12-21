//! Decode tool options and operands shared by recognition and launch admission.

pub(super) const LIBTEST_VALUE_OPTIONS: &[&str] = &["--skip", "--logfile", "--format", "--color", "--test-threads", "--shuffle-seed",
];
pub(super) const CARGO_VALUE_OPTIONS: &[&str] = &["-p", "--package", "--exclude", "--test", "--bin", "--bench", "--example", "--target", "--target-dir", "--manifest-path", "-m", "--features", "-F", "--profile", "--config", "--color", "--message-format", "-j", "--jobs", "-E", "--filterset", "--skip", "--run-ignored", "--retries", "--test-threads", "--partition", "--status-level", "--final-status-level", "--success-output", "--failure-output", "--no-tests", "--binaries-metadata", "--cargo-metadata",
];

pub(super) fn runner_flags<'a>(binary: &str, args: &'a [String]) -> Vec<&'a str> {
    let mut flags = Vec::new();
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        if arg == "--" { break; }
        let (flag, inline) = arg.split_once('=').map_or((arg.as_str(), false), |(flag, _)| (flag, true));
        flags.push(flag);
        index += 1 + if inline { 0 } else { runner_option_value_count(binary, flag) };
    }
    flags
}

pub(super) fn option_flags<'a>(args: &'a [String], value_options: &[&str]) -> Vec<&'a str> {
    let mut flags = Vec::new();
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        let (flag, inline) = arg.split_once('=').map_or((arg.as_str(), false), |(flag, _)| (flag, true));
        flags.push(flag);
        index += if !inline && value_options.contains(&flag) { 2 } else { 1 };
    }
    flags
}

pub(super) fn pytest_args<'a>(binary: &str, args: &'a [String]) -> Option<&'a [String]> {
    if binary == "pytest" {
        Some(args)
    } else if is_python_launcher(binary) {
        let (module, tail) = python_module(args)?;
        (module == "pytest").then_some(tail)
    } else {
        None
    }
}

pub(super) fn pytest_options(args: &[String]) -> Vec<&str> {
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

pub(super) fn pytest_info_only(flags: &[&str]) -> bool {
    flags.iter().any(|flag| matches!(*flag, "--help" | "-h" | "--version" | "-V"))
}

pub(super) fn unittest_info_only(args: &[String]) -> bool {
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

pub(super) fn python_inline_code(args: &[String]) -> Option<&str> {
    match decode_python_invocation(args)?.operand? {
        PythonOperand::Code(code) => Some(code),
        _ => None,
    }
}

pub(super) fn python_interactive(args: &[String]) -> bool {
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

pub(super) fn cargo_subcommand_index(args: &[String]) -> Result<Option<usize>, ()> {
    let (subcommand, _) = cargo_global_arguments(args)?;
    if let Some(index) = subcommand
        && cargo_option_args(args, index).iter()
            .any(|argument| matches!(argument.as_str(), "--help" | "-h"))
    {
        return Ok(None);
    }
    Ok(subcommand)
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
        if matches!(flag, "--color" | "--config" | "-Z" | "-C") {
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

pub(super) fn cargo_uses_caller_cwd(args: &[String]) -> bool {
    matches!(cargo_global_arguments(args), Ok((_, false)))
}

pub(super) fn node_command_index(binary: &str, args: &[String]) -> Option<usize> {
    let mut index = 0;
    while let Some(argument) = args.get(index) {
        if argument == "--" {
            return args.get(index + 1).map(|_| index + 1);
        }
        let takes_value = node_project_option_takes_value(binary, argument);
        if takes_value {
            index += 2;
        } else if argument.starts_with('-') {
            index += 1;
        } else {
            return Some(index);
        }
    }
    None
}

// A missing or opaque child is still an exec invocation: it cannot inherit
// the caller's repository runner or working directory.
pub(super) fn node_exec_arguments<'a>(binary: &str, args: &'a [String]) -> Option<&'a [String]> {
    if !matches!(binary, "npm" | "pnpm" | "yarn") {
        return None;
    }
    let index = node_command_index(binary, args)?;
    (args[index] == "exec").then_some(&args[index + 1..])
}

pub(super) fn node_project_option_takes_value(binary: &str, option: &str) -> bool {
    matches!(
        (binary, option),
        ("npm" | "npx", "--prefix" | "--workspace" | "-w")
            | ("pnpm", "--dir" | "-C" | "--filter" | "-F" | "--filter-prod")
            | ("yarn", "--cwd")
    )
}

pub(super) enum NodeExecChild<'a> {
    Command(&'a str, &'a [String]),
    Shell(&'a str),
}

/// npm recognizes package and workspace selectors and a literal shell call
/// after `exec`. Do not interpret their option values as positional children.
pub(super) fn node_exec_child<'a>(binary: &str, mut args: &'a [String]) -> Option<NodeExecChild<'a>> {
    let mut call = None;
    while let Some((head, tail)) = args.split_first() {
        if head == "--" {
            args = tail;
            break;
        }
        if !head.starts_with('-') {
            break;
        }
        if binary != "npm" {
            return None;
        }
        let (option, inline_value) = head
            .split_once('=')
            .map_or((head.as_str(), None), |(option, value)| (option, Some(value)));
        let is_call = matches!(option, "--call" | "-c");
        if !(is_call || node_project_option_takes_value(binary, option) || option == "--package") {
            return None;
        }
        let (value, remaining) = if let Some(value) = inline_value {
            (value, tail)
        } else {
            let (value, remaining) = tail.split_first()?;
            (value.as_str(), remaining)
        };
        if is_call {
            call = Some(value);
        }
        args = remaining;
    }
    if let Some(script) = call {
        // npm rejects --call together with positional arguments.
        return args.is_empty().then_some(NodeExecChild::Shell(script));
    }
    let (program, args) = args.split_first()?;
    (!program.starts_with('-')).then_some(NodeExecChild::Command(program.as_str(), args))
}

pub(super) fn runner_option_value_count(binary: &str, option: &str) -> usize {
    match binary {
        "just" => just_option_value_count(option),
        "make" => match option {
            "-C" | "-f" | "-I" | "-o" | "-W" | "--assume-new" | "--assume-old" | "--directory"
            | "--eval" | "--file" | "--include-dir" | "--makefile" | "--new-file"
            | "--old-file" | "--what-if" => 1,
            _ => 0,
        },
        "task" => match option {
            "-C"
            | "-d"
            | "-I"
            | "-o"
            | "-t"
            | "--completion"
            | "--concurrency"
            | "--dir"
            | "--interval"
            | "--output"
            | "--output-group-begin"
            | "--output-group-end"
            | "--sort"
            | "--taskfile" => 1,
            _ => 0,
        },
        "mvn" | "mvnw" => match option {
            "-b"
            | "-D"
            | "-emp"
            | "-ep"
            | "-f"
            | "-gs"
            | "-l"
            | "-P"
            | "-pl"
            | "-rf"
            | "-s"
            | "-t"
            | "-T"
            | "--activate-profiles"
            | "--builder"
            | "--define"
            | "--encrypt-master-password"
            | "--encrypt-password"
            | "--file"
            | "--global-settings"
            | "--log-file"
            | "--projects"
            | "--resume-from"
            | "--settings"
            | "--threads"
            | "--toolchains" => 1,
            _ => 0,
        },
        "gradle" | "gradlew" => match option {
            "-x"
            | "--exclude-task"
            | "-b"
            | "-c"
            | "-g"
            | "-I"
            | "-p"
            | "--build-file"
            | "--configuration-cache-problems"
            | "--console"
            | "--dependency-verification"
            | "--gradle-user-home"
            | "--init-script"
            | "--priority"
            | "--project-cache-dir"
            | "--project-dir"
            | "--settings-file"
            | "--warning-mode"
            | "--write-verification-metadata" => 1,
            _ => 0,
        },
        _ => 0,
    }
}

pub(super) fn just_option_value_count(option: &str) -> usize {
    match option {
        "--set" => 2,
        "-C"
        | "-E"
        | "-F"
        | "-d"
        | "-f"
        | "--alias-style"
        | "--ceiling"
        | "--chooser"
        | "--color"
        | "--command-color"
        | "--cygpath"
        | "--directory"
        | "--dotenv-command"
        | "--dotenv-filename"
        | "--dotenv-path"
        | "--dump-format"
        | "--evaluate-format"
        | "--file"
        | "--group"
        | "--indentation"
        | "--jobs"
        | "--justfile"
        | "--justfile-name"
        | "--list-heading"
        | "--list-prefix"
        | "--shell"
        | "--shell-arg"
        | "--tempdir"
        | "--timestamp-format"
        | "--working-directory" => 1,
        _ => 0,
    }
}
