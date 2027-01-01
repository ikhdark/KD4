//! Says what kind of failure a failed build, check, test or program run is, and what it names.

mod environment;
mod findings;
mod located;
mod reader;
mod test_names;

use serde::Deserialize;
use serde::Serialize;

const LINK_REMEDY: &str = "The linker found no definition for a symbol: add the library, build script or definition that provides it.";
const STALE_LOCKFILE_REMEDY: &str = "The lock file does not match the manifests and a locked run may not change it: update the lock file, then run this again. If somebody else is changing the manifests, leave that update to them and wait.";
const TOOLCHAIN_REMEDY: &str = "A dependency is missing for this compiler or was built by another one: use the toolchain and flags that built it, or rebuild it.";
const MISSING_PROGRAM_REMEDY: &str = "A program is not installed or not on PATH: correct its name, give its full path or install it.";
const MISSING_PATH_REMEDY: &str = "A file, folder or module was not found where the command looked: correct the path or the working directory, or create it.";
const ACCESS_DENIED_REMEDY: &str = "Windows refused access: use a place that may be written, or ask for the permission the command needs.";
const FILE_IN_USE_REMEDY: &str = "Another process holds the file or port: wait for it or stop it if it is yours, then run this again.";
const OUT_OF_RESOURCES_REMEDY: &str = "The machine ran out of memory, paging file or disk space: free some or run fewer jobs, then run this again.";
const NETWORK_REMEDY: &str = "A remote address could not be reached or refused the request: check the address and the connection, or work offline.";
const CRASH_REMEDY: &str = "The program ended abnormally: find the cause at the panic location or in the code that ran last.";
const SCRIPT_ERROR_REMEDY: &str = "A script stopped on its own error: correct it where it is written, in its file or in the command.";

/// The most problems, and the most units, that one failure lists.
const MAX_PROBLEMS: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    CompileError,
    LintFinding,
    TestFailure,
    LinkError,
    StaleLockfile,
    ToolchainMismatch,
    MissingProgram,
    MissingPath,
    AccessDenied,
    FileInUse,
    OutOfResources,
    Network,
    Crash,
    ScriptError,
    Unknown,
}

impl FailureClass {
    /// Whether editing project source is what normally settles it; false = the environment, a
    /// tool, or the command line. An unknown failure is not blamed on the environment.
    pub fn source_can_fix(self) -> bool {
        match self {
            Self::CompileError
            | Self::LintFinding
            | Self::TestFailure
            | Self::LinkError
            | Self::Crash
            | Self::ScriptError
            | Self::Unknown => true,
            Self::StaleLockfile
            | Self::ToolchainMismatch
            | Self::MissingProgram
            | Self::MissingPath
            | Self::AccessDenied
            | Self::FileInUse
            | Self::OutOfResources
            | Self::Network => false,
        }
    }

    /// What settles it, for the model; None where the class says it all.
    pub fn remedy(self) -> Option<&'static str> {
        match self {
            Self::CompileError | Self::LintFinding | Self::TestFailure | Self::Unknown => None,
            Self::LinkError => Some(LINK_REMEDY),
            Self::StaleLockfile => Some(STALE_LOCKFILE_REMEDY),
            Self::ToolchainMismatch => Some(TOOLCHAIN_REMEDY),
            Self::MissingProgram => Some(MISSING_PROGRAM_REMEDY),
            Self::MissingPath => Some(MISSING_PATH_REMEDY),
            Self::AccessDenied => Some(ACCESS_DENIED_REMEDY),
            Self::FileInUse => Some(FILE_IN_USE_REMEDY),
            Self::OutOfResources => Some(OUT_OF_RESOURCES_REMEDY),
            Self::Network => Some(NETWORK_REMEDY),
            Self::Crash => Some(CRASH_REMEDY),
            Self::ScriptError => Some(SCRIPT_ERROR_REMEDY),
        }
    }
}

/// One thing that a failed run names. The path is as printed. For a failed test the message is
/// its full name, without a code or a path: where a test panics may change between runs.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Problem {
    pub code: Option<String>,
    pub message: String,
    pub path: Option<String>,
    pub line: Option<u32>,
}

impl Problem {
    fn of(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            ..Self::default()
        }
    }

    /// The same problem in two runs: edits shift lines, and tools print paths differently.
    pub fn is_same(&self, other: &Self) -> bool {
        self.code == other.code
            && self.message == other.message
            && match (&self.path, &other.path) {
                (Some(path), Some(other)) => is_same_path(path, other),
                (None, None) => true,
                _ => false,
            }
    }
}

fn is_same_path(path: &str, other: &str) -> bool {
    let comparable = |byte: u8| match byte {
        b'\\' => b'/',
        byte => byte.to_ascii_lowercase(),
    };
    path.bytes()
        .map(comparable)
        .eq(other.bytes().map(comparable))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Failure {
    pub class: FailureClass,
    /// What the run names for its class, in order.
    pub problems: Vec<Problem>,
    /// Crates, packages, projects or targets that did not build, in order.
    pub failed_units: Vec<String>,
    /// Further problems that are not listed.
    pub omitted: usize,
}

/// Reads the output of a run that failed. The output has no terminal escapes.
pub fn read_failure(output: &str, exit_code: Option<i32>) -> Failure {
    reader::read(output).into_failure(exit_code)
}

/// What a later failure of the same check says against an earlier one. Only listed problems are
/// compared, so it is incomplete when a failure omits some.
#[derive(Clone, Debug, Default)]
pub struct Progress {
    /// How many problems of the earlier failure the later one no longer names.
    pub cleared: usize,
    pub same: Vec<Problem>,
    pub new: Vec<Problem>,
}

pub fn progress(earlier: &Failure, later: &Failure) -> Progress {
    let mut left = earlier.problems.iter().collect::<Vec<_>>();
    let mut progress = Progress::default();
    for problem in &later.problems {
        // Each earlier problem accounts for one later problem.
        match left.iter().position(|earlier| earlier.is_same(problem)) {
            Some(index) => {
                left.remove(index);
                progress.same.push(problem.clone());
            }
            None => progress.new.push(problem.clone()),
        }
    }
    progress.cleared = left.len();
    progress
}
