//! Owns which files and packages a build compiles.

use codex_shell_command::launch::FoundCommand;
use codex_shell_command::launch::TypeScriptArgument;
use codex_shell_command::launch::program_name;
use codex_shell_command::launch::typescript_arguments;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;

use super::crates::refer_to;
use super::edit::COMPILED;
use super::edit::Edit;
use super::libraries::Library;
use super::libraries::libraries;
use super::modules::C;
use super::modules::Inputs;
use super::names::file_key;
use super::names::has_ending;
use super::names::keys;
use super::packages::home;

const MAX_RESPONSE_BYTES: u64 = 512 * 1024;
const STANDARD_INPUT: &str = "-";
/// The option in front of what a compiler writes.
pub(super) const OUTPUT: &str = "-o";
/// The options in front of the folders where a C compiler looks for headers.
const HEADERS: &[&str] = &["-I", "/I", "-isystem", "-iquote"];
/// The options with which C compilers stop before they link, and with which rustc makes a test program.
const PARTS_ONLY: &[&str] = &["-c", "/c", "--test"];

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
    /// A compiler that is given its files.
    Named { inputs: Inputs, libraries: Vec<Library>, output: Option<String> },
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
            ("cargo" | "cargo-real", None) => project(&["rs"]),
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

    /// What a compiler reads that makes an object file or a test program. Neither is a program to run.
    pub(super) fn of_part(command: &FoundCommand, folder: &Path) -> Option<Self> {
        let is_part = command.argv.iter().any(|arg| PARTS_ONLY.contains(&arg.as_str()));
        let build = is_part.then(|| Self::by(command, folder, None))?;
        matches!(build.compiles, Compiles::Named { .. }).then_some(build)
    }

    pub(super) fn by_script(folder: &Path) -> Self {
        Self { compiles: Compiles::Something { folder: file_key(folder) } }
    }

    pub(super) fn covers(&self, edit: &Edit) -> bool {
        match &self.compiles {
            Compiles::Packages(crates) => edit.package_key().is_some_and(|package| crates.packages.contains(package))
                || edit.is_below(&crates.directories),
            Compiles::Named { inputs, .. } => inputs.hold(edit),
            Compiles::Project { languages, folder } => edit.is_in(languages) && edit.is_near(folder),
            Compiles::Web { packages, .. } => edit.is_web() && packages.iter().any(|package| edit.belongs_to(package)),
            Compiles::Something { folder } => edit.is_near(folder),
        }
    }

    /// Whether a compiler was given the file itself.
    pub(super) fn is_given(&self, edit: &Edit) -> bool {
        matches!(self.compiles, Compiles::Named { .. }) && self.covers(edit)
    }

    /// Whether a compiler was told to write this file, given by its key.
    pub(super) fn is_told_to_write(&self, key: &String) -> bool {
        matches!(&self.compiles, Compiles::Named { output: Some(output), .. } if output == key)
    }

    /// What it links beside the files that it compiles.
    pub(super) fn libraries(&self) -> &[Library] {
        match &self.compiles {
            Compiles::Named { libraries, .. } => libraries,
            _ => &[],
        }
    }

    /// Whether what it wrote at this time uses one of its libraries. None if that cannot be told.
    pub(super) fn uses(&self, library: &Library, written: SystemTime) -> Option<bool> {
        let Compiles::Named { inputs, libraries, .. } = &self.compiles else { return None };
        let refers_to = |library: &Library| refer_to(&inputs.files, library.name.as_ref()?, written);
        if refers_to(library)? {
            return Some(true);
        }
        // Another library can use this one in turn, which only a list of its sources rules out.
        let is_hidden = libraries.iter().filter(|other| other.name.is_some() && !other.is_listed())
            .any(|other| refers_to(other) != Some(false));
        (!is_hidden).then_some(false)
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
    let responses = args.iter().filter_map(|arg| arg.strip_prefix('@')).map(|file| folder.join(file));
    let responses = responses.filter(|file| file.metadata().is_ok_and(|metadata| metadata.len() <= MAX_RESPONSE_BYTES));
    let responses = responses.filter_map(|file| std::fs::read_to_string(file).ok()).collect::<Vec<_>>();
    // A response file holds one argument in each line, where a path can contain spaces, or several.
    let words = args.iter().map(String::as_str).chain(responses.iter().flat_map(|text| text.lines().chain(text.split_whitespace())));
    let words = words.map(|word| word.trim().trim_matches('"')).flat_map(|word| expanded(word, folder)).collect::<Vec<_>>();
    let words = words.iter().map(String::as_str).collect::<Vec<_>>();
    let sources = words.iter().map(|word| folder.join(word)).filter(|file| has_ending(file, COMPILED) && file.is_file());
    let mut given = sources.filter_map(|file| std::path::absolute(file).ok()).collect::<Vec<_>>();
    // The compiler reads its entry from the standard input and finds the modules in its folder.
    if args.iter().any(|arg| arg == STANDARD_INPUT) {
        given.push(folder.join(STANDARD_INPUT));
    }
    let headers = values(&words, HEADERS).into_iter().map(|place| folder.join(place)).collect::<Vec<_>>();
    let output = values(&words, &[OUTPUT]).last().map(|file| file_key(&folder.join(file)));
    Compiles::Named { inputs: Inputs::of(given, &headers), libraries: libraries(&words, folder), output }
}

/// What stands behind these options, in the same word or in the next one.
pub(super) fn values<'a>(words: &[&'a str], options: &[&str]) -> Vec<&'a str> {
    let value = |(at, word): (usize, &&'a str)| {
        let rest = options.iter().find_map(|option| word.strip_prefix(option))?;
        if rest.is_empty() { words.get(at + 1).copied() } else { Some(rest) }
    };
    words.iter().enumerate().filter_map(value).collect()
}

/// The files that a name with `*` stands for. On Windows a compiler has to look for them itself.
fn expanded(word: &str, folder: &Path) -> Vec<String> {
    let path = folder.join(word);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let Some((start, end)) = name.split_once('*') else { return vec![word.to_owned()] };
    let entries = path.parent().and_then(|folder| folder.read_dir().ok()).into_iter().flatten().flatten();
    let is_meant = |file: &PathBuf| {
        let name = file.file_name().unwrap_or_default().to_string_lossy();
        name.len() >= start.len() + end.len() && name.starts_with(start) && name.ends_with(end)
    };
    entries.map(|entry| entry.path()).filter(is_meant).map(|file| file.to_string_lossy().into_owned()).collect()
}
