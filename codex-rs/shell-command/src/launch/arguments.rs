//! Decodes tool options and operands.

mod cargo;
mod node;
mod powershell;
mod python;
mod wrappers;

pub use cargo::cargo_global_option_takes_value;
pub use cargo::cargo_option;
pub use cargo::cargo_option_args;
pub use cargo::cargo_subcommand_index;
pub use cargo::cargo_words;
pub(super) use node::NODE_PRELOADS;
pub(super) use node::node_command_index;
pub(super) use node::node_option_takes_value;
pub(super) use node::node_options;
pub(super) use node::node_reads_input;
pub use node::node_project_option_takes_value;
pub(super) use node::node_script;
pub(super) use node::runtime_script;
pub use powershell::PowershellStart;
pub use powershell::powershell_start;
pub use python::is_python_launcher;
pub use python::pytest_words;
pub use python::python_module;
pub(super) use python::python_reads_input;
pub(super) use python::python_script;
pub(super) use python::python_start;
pub(super) use wrappers::wrapped_command;

/// The words of a command line, each option beside the value that it takes. A word without a
/// dash in front is an operand.
pub fn option_words<'a>(
    args: &'a [String],
    takes_value: impl Fn(&str) -> bool,
) -> impl Iterator<Item = (&'a str, Option<&'a str>)> {
    words(args, |arg| arg.split_once('=').map_or((arg, None), |(flag, value)| (flag, Some(value))), takes_value)
}

fn words<'a>(
    args: &'a [String],
    split: impl Fn(&'a str) -> (&'a str, Option<&'a str>),
    takes_value: impl Fn(&str) -> bool,
) -> impl Iterator<Item = (&'a str, Option<&'a str>)> {
    let mut args = args.iter().map(String::as_str);
    std::iter::from_fn(move || {
        let arg = args.next()?;
        if !arg.starts_with('-') {
            return Some((arg, None));
        }
        let (flag, value) = split(arg);
        let value = value.or_else(|| takes_value(flag).then(|| args.next()).flatten());
        Some((flag, value))
    })
}

pub(super) fn runner_option_value_count(binary: &str, option: &str) -> usize {
    match binary {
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
