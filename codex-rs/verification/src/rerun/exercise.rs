//! Owns what a command line shows about repository code.

use std::path::Path;
use std::path::PathBuf;

use crate::assurance::CommandScope;
use crate::assurance::command_scope;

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

fn tool(program: &str) -> String {
    Path::new(program)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn interpreter(tool: &str) -> bool {
    matches!(
        tool,
        "node" | "deno" | "bun" | "python" | "python3" | "py" | "ruby" | "php" | "lua"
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
    let tool = tool(program);
    match command_scope(program, args) {
        CommandScope::Compilation
        | CommandScope::Syntax
        | CommandScope::StaticAnalysis
        | CommandScope::Git => return Exercise::None,
        CommandScope::Launcher => return launcher(&tool, args),
        CommandScope::Unclassified if reader(&tool) => return Exercise::None,
        CommandScope::Unclassified if tool == "cargo" => return Exercise::Source,
        CommandScope::Unclassified => {}
    }
    if interpreter(&tool) {
        let file = args.iter().find(|arg| !arg.starts_with('-') && script(arg));
        // Inline code can import repository modules without naming them here.
        return file.map_or(Exercise::Unknown, |file| Exercise::File {
            path: cwd.join(file),
            built: false,
        });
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
        "cargo" => {
            let packages = |arg: &String| {
                matches!(
                    arg.as_str(),
                    "metadata"
                        | "tree"
                        | "fetch"
                        | "update"
                        | "search"
                        | "info"
                        | "clean"
                        | "add"
                        | "remove"
                        | "vendor"
                        | "pkgid"
                        | "--version"
                        | "-V"
                )
            };
            return if args.iter().any(packages) {
                Exercise::None
            } else {
                Exercise::Unknown
            };
        }
        _ => return Exercise::Unknown,
    }
    let words = args
        .iter()
        .flat_map(|arg| arg.split(|c: char| c.is_whitespace() || "\"'`&|;(){},".contains(c)))
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    let runs = words.iter().enumerate().any(|(at, word)| {
        let name = self::tool(word);
        let next = words.get(at + 1).copied().unwrap_or_default();
        extension(word) == "exe"
            && !matches!(name.as_str(), "git" | "cargo" | "rustc")
            && !reader(&name)
            || script(word)
            || interpreter(&name)
            || matches!(
                name.as_str(),
                "npm" | "npx" | "pnpm" | "yarn" | "just" | "make" | "dotnet"
            )
            || name == "cargo" && matches!(next, "run" | "r" | "test" | "t" | "nextest" | "bench")
    });
    if runs {
        Exercise::Unknown
    } else {
        Exercise::None
    }
}
