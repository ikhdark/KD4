//! Owns what a command line shows about repository code.

use std::path::Path;
use std::path::PathBuf;

use crate::assurance::CommandScope;
use crate::assurance::cargo_verb_runs;
use crate::assurance::command_scope;
use crate::assurance::is_cargo;
use crate::assurance::is_interpreter;
use crate::assurance::tool_name;

/// What a command shows about repository code.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Exercise {
    /// Runs this file. A built program holds code from when it was built.
    File { path: PathBuf, built: bool },
    /// Builds and runs repository code without naming one file.
    Source,
    /// A shell, task runner or inline script that may run repository code.
    Unknown,
    /// Checks, Git and tools that only read.
    None,
}

fn extension(path: &str) -> String {
    Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn script(path: &str) -> bool {
    matches!(
        extension(path).as_str(),
        "js" | "mjs"
            | "cjs"
            | "ts"
            | "mts"
            | "cts"
            | "py"
            | "rb"
            | "php"
            | "lua"
            | "ps1"
            | "cmd"
            | "bat"
    )
}

/// Installed tools that read files and never run them.
fn reader(tool: &str) -> bool {
    matches!(
        tool,
        "rg" | "fd" | "jq" | "gh" | "curl" | "where" | "findstr" | "sqlite3"
    )
}

pub fn exercise(command: &[String], cwd: &Path) -> Exercise {
    let Some((program, args)) = command.split_first() else {
        return Exercise::None;
    };
    let tool = tool_name(program);
    match command_scope(program, args) {
        CommandScope::Compilation
        | CommandScope::Syntax
        | CommandScope::StaticAnalysis
        | CommandScope::Git
        | CommandScope::CargoQuery => return Exercise::None,
        CommandScope::Launcher => return launcher(&tool, args),
        CommandScope::CargoRun => return Exercise::Source,
        CommandScope::Interpreter => {
            let file = args.iter().find(|arg| !arg.starts_with('-') && script(arg));
            // Inline code can import repository modules without naming them here.
            return file.map_or(Exercise::Unknown, |file| Exercise::File {
                path: cwd.join(file),
                built: false,
            });
        }
        CommandScope::Unclassified if reader(&tool) => return Exercise::None,
        CommandScope::Unclassified => {}
    }
    let mut path = cwd.join(program);
    if path.extension().is_none() {
        // Windows starts `tool` as `tool.exe`.
        path.set_extension("exe");
    }
    Exercise::File {
        path,
        built: !script(program),
    }
}

/// A shell line can run anything. It matters only if it names something runnable.
/// Task runners and wrappers name a recipe or a package, not what it runs.
fn launcher(tool: &str, args: &[String]) -> Exercise {
    match tool {
        "cmd" | "pwsh" | "powershell" | "sh" | "bash" | "zsh" | "env" | "exec" | "command"
        | "time" | "rustup" => {}
        _ => return Exercise::Unknown,
    }
    let words = args
        .iter()
        .flat_map(|arg| arg.split(|c: char| c.is_whitespace() || "\"'`&|;(){},".contains(c)))
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    let runs = words.iter().enumerate().any(|(at, word)| {
        let name = tool_name(word);
        let next = words.get(at + 1).copied().unwrap_or_default();
        extension(word) == "exe"
            && !is_cargo(&name)
            && !matches!(name.as_str(), "git" | "rustc")
            && !reader(&name)
            || script(word)
            || is_interpreter(&name)
            || matches!(
                name.as_str(),
                "npm" | "npx" | "pnpm" | "yarn" | "just" | "make" | "dotnet"
            )
            || is_cargo(&name) && cargo_verb_runs(next)
    });
    if runs {
        Exercise::Unknown
    } else {
        Exercise::None
    }
}
