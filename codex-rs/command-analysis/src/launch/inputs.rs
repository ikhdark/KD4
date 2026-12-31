//! Owns which files a build, check or test command can read, as far as its command line tells.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;

use codex_shell_command::launch::CommandClass;
use codex_shell_command::launch::FoundCommand;
use codex_shell_command::launch::LaunchContents;
use codex_shell_command::launch::TypeScriptArgument;
use codex_shell_command::launch::cargo_option_args;
use codex_shell_command::launch::cargo_subcommand_index;
use codex_shell_command::launch::is_python_launcher;
use codex_shell_command::launch::node_package_tool;
use codex_shell_command::launch::program_name;
use codex_shell_command::launch::python_module;
use codex_shell_command::launch::typescript_arguments;

use crate::managed_cargo_lane::cargo_inputs;
use crate::managed_cargo_lane::is_cargo_program;

#[derive(Debug, Default)]
pub struct LaunchInputs {
    pub files: Vec<PathBuf>,
    /// Cargo packages. A package nested below one of them is an entry of its own.
    pub packages: Vec<PathBuf>,
    /// Everything below, for a command that names nothing smaller.
    pub directories: Vec<PathBuf>,
}

/// A launch that starts anything beside one known tool can read whatever lies in the folders it
/// works in.
pub fn launch_inputs(
    contents: &LaunchContents,
    cwd: &Path,
    environment: &HashMap<String, String>,
) -> LaunchInputs {
    contents.single_work().and_then(|work| tool_inputs(work, cwd, environment)).unwrap_or_else(|| {
        let mut directories = contents
            .commands
            .iter()
            .filter(|command| command.class != CommandClass::Utility)
            .map(|command| command.place.directory(cwd))
            .collect::<BTreeSet<_>>();
        if directories.is_empty() {
            directories.insert(cwd.to_path_buf());
        }
        LaunchInputs { directories: directories.into_iter().collect(), ..Default::default() }
    })
}

/// The local packages that a Cargo command builds a program from.
pub fn cargo_packages(
    command: &FoundCommand,
    cwd: &Path,
    environment: &HashMap<String, String>,
) -> Option<LaunchInputs> {
    let (program, args) = command.argv.split_first()?;
    if !is_cargo_program(program) {
        return None;
    }
    let index = cargo_subcommand_index(args).ok()??;
    let own = cargo_option_args(args, index);
    let directory = tool_directory(command, cwd)?;
    match args.get(index)?.as_str() {
        "run" | "r" | "build" | "b" | "rustc" => cargo_inputs(own, &directory, environment),
        // It takes the folder of a local package where the others take its manifest.
        "install" => {
            let package = own.iter().enumerate().find_map(|(at, arg)| match arg.as_str() {
                "--path" => own.get(at + 1).map(String::as_str),
                arg => arg.strip_prefix("--path="),
            })?;
            let manifest = directory.join(package).join("Cargo.toml").to_string_lossy().into_owned();
            cargo_inputs(&["--manifest-path".to_owned(), manifest], &directory, environment)
        }
        _ => None,
    }
}

fn tool_directory(work: &FoundCommand, cwd: &Path) -> Option<PathBuf> {
    // An option of a wrapper can move the command to another folder.
    if work.place.selected.iter().any(|word| {
        ["-C", "--chdir", "--cwd", "--dir"].iter().any(|option| word.starts_with(option))
    }) {
        return None;
    }
    Some(work.place.directory(cwd))
}

fn tool_inputs(
    work: &FoundCommand,
    cwd: &Path,
    environment: &HashMap<String, String>,
) -> Option<LaunchInputs> {
    let directory = tool_directory(work, cwd)?;
    let (program, mut args) = work.argv.split_first()?;
    let mut tool = program_name(program);
    if matches!(tool.as_str(), "cargo" | "cargo-real") {
        let own = cargo_subcommand_index(args).ok().flatten()
            .map_or(args, |index| cargo_option_args(args, index));
        return cargo_inputs(own, &directory, environment);
    }
    if tool == "node" && let Some((name, own)) = node_package_tool(args) {
        (tool, args) = (name, own);
    }
    if matches!(tool.as_str(), "tsc" | "vue-tsc") {
        let directories = typescript_directories(args, &directory);
        return Some(LaunchInputs { directories, ..Default::default() });
    }
    let files = match (tool.as_str(), args) {
        ("node", [flag, file]) if matches!(flag.as_str(), "--check" | "-c") => std::slice::from_ref(file),
        _ if is_python_launcher(&tool) => match python_module(args)? {
            ("py_compile", files) => files,
            _ => return None,
        },
        _ => return None,
    };
    let files = files.iter().map(|file| directory.join(file)).collect();
    Some(LaunchInputs { files, ..Default::default() })
}

/// Where the sources of a TypeScript check lie: with its configuration, or with its operands.
fn typescript_directories(args: &[String], cwd: &Path) -> Vec<PathBuf> {
    let parent = |path: PathBuf| path.parent().map(Path::to_path_buf);
    let named = typescript_arguments(args)
        .filter_map(|arg| match arg {
            TypeScriptArgument::Project(path) => {
                let path = cwd.join(path);
                if path.extension().is_some() { parent(path) } else { Some(path) }
            }
            TypeScriptArgument::Source(path) => parent(cwd.join(path)),
            _ => None,
        })
        .collect::<Vec<_>>();
    if !named.is_empty() {
        return named;
    }
    let configured = cwd.ancestors().find(|directory| directory.join("tsconfig.json").is_file());
    vec![configured.unwrap_or(cwd).to_path_buf()]
}
