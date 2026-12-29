//! Owns what a Python command does.

use super::CommandClass as Class;
use super::INFORMS;
use super::app_server;
use super::class_by_name;
use super::is_process_wrapper;
use crate::launch::ScriptCode;
use crate::launch::arguments::pytest_words;
use crate::launch::arguments::python_module;
use crate::launch::arguments::python_start;
use crate::launch::is_test_path;
use crate::launch::program_name;
use crate::launch::named_script;

/// A tool that has its own command name, also when pip starts it through a Scripts launcher.
pub(super) fn started_tool(args: &[String]) -> Option<(String, &[String])> {
    let (entry, tail) = python_start(args)?;
    let name = match entry {
        ScriptCode::Module(name) => name.to_owned(),
        ScriptCode::File(file) => {
            let mut parts = file.rsplit(['/', '\\']);
            let exe = parts.next()?;
            if !exe.to_ascii_lowercase().ends_with(".exe") || !parts.next()?.eq_ignore_ascii_case("Scripts") {
                return None;
            }
            program_name(exe)
        }
        ScriptCode::Inline(_) => return None,
    };
    // Keep module-only commands such as py_compile with Python: they have no standalone class.
    let known = class_by_name(&name, tail).is_some() || is_process_wrapper(&name) || app_server(&name, tail).is_some();
    known.then_some((name, tail))
}

pub(super) fn class(args: &[String]) -> Class {
    let Some((module, tail)) = python_module(args) else {
        return match args {
            [flag] if matches!(flag.as_str(), "-VV" | "-0" | "-0p" | "--list" | "--list-paths") => Class::Utility,
            // Django's own command line.
            [script, work, ..] if program_name(script) == "manage.py" && work == "test" => Class::Tests,
            [script, work, ..] if program_name(script) == "manage.py" && work == "check" => Class::Checks,
            // Without a script it is a prompt or standard input.
            _ => named_script("python", args).map_or(Class::Run, |script| script.class()),
        };
    };
    match module {
        "unittest" | "doctest" => Class::Tests,
        "py_compile" | "compileall" => Class::Compilation,
        "build" | "nuitka" | "PyInstaller" => Class::Build,
        "json.tool" | "tabnanny" => Class::Checks,
        "pip" | "venv" | "virtualenv" | "ensurepip" => Class::Tooling,
        "coverage" => match tail.first().map(String::as_str) {
            Some("run") if tail.iter().any(|arg| matches!(arg.as_str(), "pytest" | "unittest")) => Class::Tests,
            Some("run") => Class::Run,
            _ => Class::Utility,
        },
        // A module of the project, unless it is a tool that is known by the same name.
        _ if let Some(class) = class_by_name(module, tail) => class,
        _ if matches!(tail, [only] if INFORMS.contains(&only.as_str())) => Class::Utility,
        _ if is_test_path(&format!("{}.py", module.replace('.', "/"))) => Class::Tests,
        _ => Class::Run,
    }
}

/// Whether a module is a tool or a server that is known by itself, and no code of a project.
pub(in crate::launch) fn is_known_module(module: &str) -> bool {
    matches!(module, "py_compile" | "compileall" | "build" | "nuitka" | "PyInstaller" | "json.tool" | "tabnanny"
        | "pip" | "venv" | "virtualenv" | "ensurepip" | "coverage" | "unittest" | "doctest")
        || class_by_name(module, &[]).is_some()
        || app_server(module, &["run".to_owned()]).is_some()
}

pub(super) fn pytest_class(args: &[String]) -> Class {
    const LISTINGS: &[&str] = &[
        "--collect-only", "--collectonly", "--co", "--setup-plan", "--fixtures", "--funcargs",
        "--fixtures-per-test", "--markers",
    ];
    if pytest_words(args).any(|(word, _)| word == "-V") {
        Class::Utility
    } else if pytest_words(args).any(|(word, _)| LISTINGS.contains(&word)) {
        Class::Checks
    } else {
        Class::Tests
    }
}
