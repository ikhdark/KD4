//! Owns which file of a project the words of one command start.

use codex_shell_command::launch::FoundCommand;
use codex_shell_command::launch::Script;
use codex_shell_command::launch::ScriptCode;
use codex_shell_command::launch::is_shell_script;
use codex_shell_command::launch::is_test_path;
use codex_shell_command::launch::started_script;
use codex_shell_command::launch::starts_built_program;
use std::path::Path;
use std::path::PathBuf;

use super::launch::Code;
use super::launch::Files;
use super::names;
use super::names::file_key;
use super::names::keys;
use super::packages::is_installed;
use super::script::Loaded;

pub(super) fn existing(folder: &Path, name: &str) -> Option<PathBuf> {
    std::path::absolute(folder.join(name)).ok().filter(|file| file.is_file())
}

/// Whether an argument, or the value of an option, is a file or folder that no package manager installed.
pub(super) fn names_own_path(arg: &str, folder: &Path) -> bool {
    let value = arg.split_once('=').map(|(_, value)| value);
    std::iter::once(arg).chain(value).filter(|name| !name.is_empty()).any(|name| {
        std::path::absolute(folder.join(name)).is_ok_and(|path| path.exists() && !is_installed(&path))
    })
}

/// Whether a command that looks like a test starts a script of the project after all: a folder above
/// the repository gave it the look.
pub(super) fn is_own_script(command: &FoundCommand, folder: &Path) -> bool {
    let script = match started_script(command) {
        Some(Script { code: ScriptCode::File(name), .. }) => Some(name),
        _ => command.argv.first().map(String::as_str).filter(|program| is_shell_script(program)),
    };
    let Some(script) = script.filter(|script| is_test_path(script)) else { return false };
    let file = folder.join(script);
    let repository = file.ancestors().skip(1).find(|folder| folder.join(".git").exists());
    let name = repository.and_then(|repository| file.strip_prefix(repository).ok());
    name.is_some_and(|name| !is_test_path(&name.to_string_lossy()))
}

/// The file with the code of a program: its own, or the one that its runtime is given.
pub(super) fn program_file(program: &str, tool: &str, args: &[String], folder: &Path) -> Option<PathBuf> {
    if starts_built_program(program, args) {
        return Some(PathBuf::from(program));
    }
    let after = |option: &[&str]| Some(args.get(args.iter().position(|arg| option.contains(&arg.as_str()))? + 1)?.as_str());
    match tool {
        // `dotnet exec app.dll` is how `dotnet run` starts some programs.
        "dotnet" => args.iter().take(2).find(|arg| arg.to_ascii_lowercase().ends_with(".dll")).map(|file| folder.join(file)),
        "java" => after(&["-jar"]).map(|file| folder.join(file)).or_else(|| {
            let places = after(&["-cp", "-classpath", "--class-path"])?;
            let class = args.iter().skip_while(|arg| *arg != places).skip(1).find(|arg| !arg.starts_with('-'))?;
            places.split(';').map(|place| folder.join(place).join(format!("{}.class", class.replace('.', "/")))).find(|file| file.is_file())
        }),
        _ => None,
    }
}

/// What Ruby, PHP and their kind run.
pub(super) fn interpreted(args: &[String], folder: &Path) -> Option<Code> {
    let entry = args.iter().filter(|arg| !arg.starts_with('-')).find_map(|arg| existing(folder, arg));
    let files = match entry {
        Some(entry) => {
            let loaded = Loaded::by_names(entry);
            Files {
                entry: loaded.entry.as_deref().map(file_key),
                files: keys(&loaded.files),
                serves: loaded.serves,
                ..Files::default()
            }
        }
        // Code on the command line names what it loads.
        None => Files { files: keys(&names::files(&args.join(" "), &[folder.to_path_buf()])), ..Files::default() },
    };
    (!files.files.is_empty()).then_some(Code::Files(files))
}
