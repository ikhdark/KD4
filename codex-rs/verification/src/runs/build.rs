//! Owns which files and packages a build compiles.

use codex_shell_command::launch::FoundCommand;
use codex_shell_command::launch::TypeScriptArgument;
use codex_shell_command::launch::program_name;
use codex_shell_command::launch::typescript_arguments;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use super::edit::Edit;
use super::names::file_key;
use super::names::keys;
use super::packages::home;

const C: &[&str] = &["c", "cc", "cpp", "cxx", "h", "hh", "hpp"];
const MAX_RESPONSE_BYTES: u64 = 512 * 1024;
const MAX_FILES: usize = 400;

/// The local packages that a Cargo command builds.
#[derive(Clone, Debug, Default)]
pub struct Packages {
    /// Their folders. A package below one of them is another package.
    pub packages: Vec<PathBuf>,
    /// Folders that it builds completely.
    pub directories: Vec<PathBuf>,
}

/// The packages of a Cargo build, keyed once for all the edited files.
#[derive(Clone)]
struct Crates {
    packages: BTreeSet<String>,
    directories: BTreeSet<String>,
}

impl From<Packages> for Crates {
    fn from(Packages { packages, directories }: Packages) -> Self {
        Self { packages: keys(&packages), directories: keys(&directories) }
    }
}

#[derive(Clone)]
enum Compiles {
    Packages(Crates),
    /// A compiler that is given its files. The text is its command line with its response files.
    Named { files: BTreeSet<PathBuf>, text: Arc<str> },
    Project { languages: &'static [&'static str], folder: String },
    /// Only packages selected by the build, not every package linked into the workspace.
    Web { packages: BTreeSet<String>, incremental: bool },
    Something { folder: String },
}

/// A build is evidence of freshness only for a later run, never a run itself.
#[derive(Clone)]
pub(super) struct Build {
    compiles: Compiles,
}

impl Build {
    pub(super) fn by(command: &FoundCommand, folder: &Path, packages: Option<Packages>) -> Self {
        let (program, args) = command.argv.split_first().map_or(("", [].as_slice()), |(program, args)| (program.as_str(), args));
        let project = |languages| Compiles::Project { languages, folder: file_key(folder) };
        let compiles = match (program_name(program).as_str(), packages) {
            (_, Some(packages)) => Compiles::Packages(packages.into()),
            ("cargo" | "cargo-real", None) => {
                let local = args.iter().enumerate().find_map(|(index, arg)| match arg.as_str() {
                    "--path" => args.get(index + 1).map(String::as_str),
                    _ => arg.strip_prefix("--path="),
                });
                match local {
                    Some(path) => Compiles::Packages(Packages { packages: vec![folder.join(path)], directories: Vec::new() }.into()),
                    None => project(&["rs"]),
                }
            }
            ("rustc" | "gcc" | "g++" | "cc" | "c++" | "clang" | "clang++" | "clang-cl" | "cl" | "csc" | "fsc"
                | "javac" | "kotlinc" | "scalac" | "swiftc", _) => named(args, folder),
            ("go", _) => project(&["go"]),
            ("dotnet", _) => project(&["cs", "fs"]),
            ("msbuild", _) => project(&["cs", "fs", "c", "cc", "cpp", "cxx", "h", "hh", "hpp"]),
            ("cmake" | "ninja" | "meson" | "make" | "gmake" | "mingw32-make", _) => project(C),
            ("mvn" | "mvnw" | "gradle" | "gradlew" | "sbt", _) => project(&["java", "kt", "scala"]),
            ("swift", _) => project(&["swift"]),
            ("zig", _) => project(&["zig", "c", "cc", "cpp", "cxx", "h", "hh", "hpp"]),
            ("dart" | "flutter", _) => project(&["dart"]),
            (tool, _) => web(tool, args, folder),
        };
        Self { compiles }
    }

    pub(super) fn by_script(folder: &Path) -> Self {
        Self { compiles: Compiles::Something { folder: file_key(folder) } }
    }

    pub(super) fn covers(&self, edit: &Edit) -> bool {
        match &self.compiles {
            Compiles::Packages(crates) => edit.package_key().is_some_and(|package| crates.packages.contains(package))
                || edit.is_below(&crates.directories),
            Compiles::Named { files, text } => {
                files.contains(&edit.path)
                    || files.iter().any(|file| edit.is_module_of(file))
                    // A crate that was built before is linked by its name.
                    || edit.crate_name().is_some_and(|name| text.contains(&format!("lib{name}")))
            }
            Compiles::Project { languages, folder } => edit.is_in(languages) && edit.is_near(folder),
            Compiles::Web { packages, .. } => edit.is_web() && packages.iter().any(|package| edit.belongs_to(package)),
            Compiles::Something { folder } => edit.is_near(folder),
        }
    }

    /// Only a successful incremental build can vouch for an unchanged output.
    pub(super) fn refreshes(&self, package: &str) -> bool {
        matches!(&self.compiles, Compiles::Web { packages, incremental: true } if packages.contains(package))
    }
}

fn web(tool: &str, args: &[String], folder: &Path) -> Compiles {
    let mut packages = BTreeSet::new();
    let mut incremental = matches!(tool, "turbo" | "nx");
    if matches!(tool, "tsc" | "vue-tsc") {
        incremental = args.iter().any(|arg| matches!(arg.to_ascii_lowercase().as_str(), "-b" | "--build" | "--incremental"));
        // In build mode bare operands are projects too, as in tsc -b packages/lib.
        for arg in typescript_arguments(args) {
            if let TypeScriptArgument::Project(path) | TypeScriptArgument::Source(path) = arg {
                let path = folder.join(path);
                let base = if path.is_file() { path.parent().unwrap_or(folder) } else { &path };
                packages.insert(file_key(home(base).as_deref().unwrap_or(base)));
            }
        }
    }
    if packages.is_empty() {
        packages.insert(file_key(home(folder).as_deref().unwrap_or(folder)));
    }
    Compiles::Web { packages, incremental }
}

fn named(args: &[String], folder: &Path) -> Compiles {
    let mut text = args.join(" ");
    for file in args.iter().filter_map(|arg| arg.strip_prefix('@')).map(|file| folder.join(file)) {
        if file.metadata().is_ok_and(|metadata| metadata.len() <= MAX_RESPONSE_BYTES) {
            text.push(' ');
            text.push_str(&std::fs::read_to_string(file).unwrap_or_default());
        }
    }
    let sources = text.split_whitespace().map(|word| folder.join(word.trim_matches('"')));
    let sources = sources.filter(|file| file.extension().is_some() && file.is_file());
    let mut open = sources.filter_map(|file| std::path::absolute(file).ok()).collect::<Vec<_>>();
    let mut files = BTreeSet::new();
    while let Some(file) = open.pop() {
        if files.len() < MAX_FILES && files.insert(file.clone()) {
            open.extend(included(&file));
        }
    }
    Compiles::Named { files, text: text.into() }
}

/// The sources that `#include "calc.h"` or `#[path = "../calc.rs"]` add.
fn included(source: &Path) -> Vec<PathBuf> {
    let is_readable = source.metadata().is_ok_and(|metadata| metadata.len() <= MAX_RESPONSE_BYTES);
    let text = is_readable.then(|| std::fs::read_to_string(source).ok()).flatten().unwrap_or_default();
    let lines = text.lines().map(str::trim_start).filter(|line| line.starts_with("#include") || line.contains("path = \"") || line.contains("include!("));
    let folder = source.parent().unwrap_or(source);
    let files = lines.filter_map(|line| line.split('"').nth(1)).map(|name| folder.join(name));
    files.filter(|file| file.is_file()).filter_map(|file| std::path::absolute(file).ok()).collect()
}
