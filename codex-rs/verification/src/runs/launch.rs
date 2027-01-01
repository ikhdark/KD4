//! Owns what one program runs, builds and goes to of a project's code, as far as that can be shown.

use codex_shell_command::launch::AppServer;
use codex_shell_command::launch::FoundCommand;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use super::build::Build;
use super::build::Packages;
use super::copies::Copies;
use super::names::Words;
use super::program::Program;
use super::shell::Shell;
use super::visit::Visit;

/// What the host knows about a command beside its programs.
pub struct Surroundings {
    pub environment: HashMap<String, String>,
    /// The complete call that started it, where the same call can start it again.
    pub call: Option<Arc<serde_json::Value>>,
    /// The files that this work has changed so far.
    pub edited: Vec<PathBuf>,
    /// The local packages that a Cargo command builds in a folder with an environment.
    pub packages: fn(&FoundCommand, &Path, &HashMap<String, String>) -> Option<Packages>,
}

/// One program, read when it starts. What it starts in turn is a program of its own.
#[derive(Default)]
pub(super) struct Launch {
    pub(super) runs: Vec<Run>,
    pub(super) build: Option<Build>,
    /// The sources of an object file or a test program that it makes. Neither is a program to run.
    pub(super) part: Option<Build>,
    /// Running programs that it can use.
    pub(super) visits: Vec<Visit>,
    /// What it starts belongs to a build, a check or a test.
    pub(super) checks: bool,
    /// It picks up later edits by itself.
    pub(super) follows_changes: bool,
    /// It changes sources in their layout only.
    pub(super) only_formats: bool,
    /// What the text of a shell says about the commands in it.
    pub(super) shell: Option<Shell>,
    /// The edited files that it runs under another name.
    pub(super) copies: Copies,
}

pub(super) struct Run {
    /// The command, for a reader.
    pub(super) text: String,
    /// The folder that it was started in, as a key.
    pub(super) place: String,
    pub(super) code: Code,
    pub(super) ends: Ends,
}

/// Where the result of a run can be seen.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Ends {
    /// A program of its own ended.
    AsProgram,
    /// PowerShell ran it itself, and its exit code can be that of the run.
    WithShell,
    /// PowerShell ran it itself and went on with something else.
    Unseen,
}

pub(super) enum Code {
    /// A program file, with the code that it was built from.
    Program(Program),
    Files(Files),
    /// What a tool starts of the project of its folder, after it has built it.
    Built { build: Build, is_built_now: bool },
    Project(Project),
    /// These folders were put on another machine. The text names that machine, or the output does.
    Deployed { folders: BTreeSet<String>, settings: String },
    /// A script that can load more than its text names, of files with these endings. The files that
    /// it does name are known.
    Open { files: BTreeSet<String>, words: Words, endings: &'static [&'static str] },
    /// Nothing shows which files it uses.
    Unknown,
    /// An installed tool that was given nothing of the project. What it prints is still its own.
    Installed,
}

/// Files that a program loads, all by their keys.
#[derive(Default)]
pub(super) struct Files {
    /// The file that it starts with. Absent for code on the command line.
    pub(super) entry: Option<String>,
    /// A local page reached through a successful browser operation, not only named in a script.
    pub(super) browser_page: bool,
    pub(super) files: BTreeSet<String>,
    /// Exact imports whose target was missing when the consumer ran.
    pub(super) missing: BTreeSet<String>,
    /// Everything in these folders can be loaded.
    pub(super) folders: BTreeSet<String>,
    /// The packages of which it loads what a build left.
    pub(super) built: Vec<BuiltPart>,
    /// It can also deliver other files to a browser.
    pub(super) serves: bool,
}

/// The project of these folders, through a server or an app that runs these languages.
pub(super) struct Project {
    pub(super) server: AppServer,
    pub(super) languages: &'static [&'static str],
    /// The actual document root, which can be narrower than the package.
    pub(super) root: PathBuf,
    pub(super) static_only: bool,
    pub(super) folders: BTreeSet<String>,
    pub(super) built: Vec<BuiltPart>,
}

/// What a build left of a package, where a program uses that instead of the sources.
pub(super) struct BuiltPart {
    pub(super) package: String,
    /// Other packages whose code it can hold.
    pub(super) linked: BTreeSet<String>,
    /// The newest of its files that the program uses.
    pub(super) written: Option<SystemTime>,
    /// The newest file of all that a build left there.
    pub(super) newest: Option<SystemTime>,
}

/// When a build last wrote one of the files.
pub(super) fn newest<'a>(files: impl IntoIterator<Item = &'a PathBuf>) -> Option<SystemTime> {
    files.into_iter().filter_map(|file| file.metadata().ok()?.modified().ok()).max()
}
