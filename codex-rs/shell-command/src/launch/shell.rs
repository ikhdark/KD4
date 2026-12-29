//! Single literal commands of a shell, and the wrappers that start another command.

/// The argv of a script that is one deterministic command. Sequences, pipelines
/// and shell expansion have none.
pub fn standalone_argv(script: &str) -> Option<Vec<String>> {
    let tree = crate::bash::try_parse_shell(script)?;
    let (mut commands, operators) =
        crate::bash::try_parse_word_only_commands_with_operators(&tree, script)?;
    (commands.len() == 1 && operators.is_empty()).then(|| commands.remove(0))
}

/// Static execution-envelope decoding. Unsupported target-changing modes stay opaque.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionWrapper {
    Child(usize),
    NonExecution,
    Opaque,
}

/// Wrapper names understood by [`decode_execution_wrapper`]. Callers own
/// executable normalization and the consequences of an opaque wrapper.
pub fn is_execution_wrapper(binary: &str) -> bool {
    matches!(binary, "env" | "command" | "time" | "exec" | "rustup")
}

pub fn decode_execution_wrapper(binary: &str, args: &[String]) -> ExecutionWrapper {
    if binary == "rustup" {
        let mut index = args
            .iter()
            .take_while(|arg| matches!(arg.as_str(), "-q" | "--quiet" | "-v" | "--verbose"))
            .count();
        // All others manage toolchains or print where a tool lives.
        if args.get(index).is_none_or(|arg| arg != "run") {
            return ExecutionWrapper::NonExecution;
        }
        index += 1;
        if args.get(index).is_some_and(|arg| arg == "--install") {
            index += 1;
        }
        if args
            .get(index)
            .is_none_or(|arg| arg.is_empty() || arg.starts_with('-'))
        {
            return ExecutionWrapper::Opaque;
        }
        index += 1; // toolchain, not a command or a test selector
        if args.get(index).is_some_and(|arg| arg == "--") {
            index += 1;
        }
        return if args.get(index).is_some_and(|arg| !arg.starts_with('-')) {
            ExecutionWrapper::Child(index)
        } else {
            ExecutionWrapper::Opaque
        };
    }
    let mut index = 0;
    let mut options = true;
    while let Some(arg) = args.get(index) {
        if options && arg == "--" {
            options = false;
            index += 1;
            continue;
        }
        if binary == "env" && is_shell_assignment(arg) {
            options = false;
            index += 1;
            continue;
        }
        if !options || !arg.starts_with('-') {
            return ExecutionWrapper::Child(index);
        }
        match (binary, arg.as_str()) {
            ("command", "-v" | "-V") | ("env" | "time", "--help" | "--version") => {
                return ExecutionWrapper::NonExecution;
            }
            ("command", "-p")
            | ("exec", "-c" | "-l")
            | ("env", "-i" | "--ignore-environment" | "-")
            | (
                "time",
                "-p" | "--portability" | "-v" | "--verbose" | "-a" | "--append" | "-q" | "--quiet",
            ) => {
                index += 1;
            }
            ("env", "-u" | "--unset" | "-C" | "--chdir")
            | ("exec", "-a")
            | ("time", "-o" | "--output" | "-f" | "--format") => {
                if args.get(index + 1).is_none() {
                    return ExecutionWrapper::Opaque;
                }
                index += 2;
            }
            ("env", _)
                if arg.starts_with("--unset=")
                    || arg.starts_with("--chdir=")
                    || (arg.starts_with("-u") && arg.len() > 2)
                    || (arg.starts_with("-C") && arg.len() > 2) =>
            {
                index += 1;
            }
            ("time", _) if arg.starts_with("--output=") || arg.starts_with("--format=") => {
                index += 1;
            }
            _ => return ExecutionWrapper::Opaque,
        }
    }
    ExecutionWrapper::Opaque
}

fn is_shell_assignment(argument: &str) -> bool {
    let Some((name, _)) = argument.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name.chars().enumerate().all(|(index, character)| {
            character == '_'
                || character.is_ascii_alphanumeric() && (index > 0 || !character.is_ascii_digit())
        })
}
