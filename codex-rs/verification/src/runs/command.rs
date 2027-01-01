//! Owns the programs of one command: who started whom, how each of them ended, and what used it.

use codex_utils_pty::ProcessDetails;
use codex_utils_pty::StartedProgram;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;
use std::time::SystemTime;

use super::End;
use crate::ledger::ExpectedCase;
use super::launch::Launch;
use super::launch::Surroundings;
use super::output::Printed;
use super::reader;
use super::visit::Target;
use super::visit::Visitor;

/// Windows sets the start of a process by a clock that is this coarse.
const CLOCK_STEP: Duration = Duration::from_millis(16);
/// How PowerShell and .NET end another program, and how Ctrl-C does.
const STOPPED: &[i32] = &[-1, 0xC000_013A_u32.cast_signed()];
/// Python could not write its last output, because the reader was gone.
const PYTHON_CUT: i32 = 120;

/// Lists every program that a command has started so far, in the order of their start.
pub type Programs = Arc<dyn Fn() -> Vec<StartedProgram> + Send + Sync>;

#[derive(Clone)]
pub(super) struct Process {
    pub(super) details: Arc<ProcessDetails>,
    /// The program of the same command that started it.
    pub(super) parent: Option<usize>,
    pub(super) launch: Arc<Launch>,
    pub(super) end: Option<(SystemTime, i32)>,
    /// The ports that it was seen to listen on.
    pub(super) ports: BTreeSet<u16>,
    /// Outgoing client PID and listener port, never a process-wide last connection.
    pub(super) connected: BTreeMap<(u32, u16), SystemTime>,
    pub(super) asked: Vec<Arc<Asked>>,
    /// Where it went has been followed.
    pub(super) is_followed: bool,
}

/// Something used a program while it ran.
#[derive(Clone, Debug)]
pub(super) struct Asked {
    pub(super) occurrence: u64,
    /// Index of the actual listener in this command, even for a wrapping project server.
    pub(super) listener: usize,
    pub(super) by: Visitor,
    pub(super) target: Target,
    /// Keep both bounds. An edit during a client operation cannot be assumed to have loaded.
    pub(super) started: SystemTime,
    pub(super) at: SystemTime,
    pub(super) response: Response,
    /// The files of the requested page, by canonical path and exact revision. None if the address
    /// does not name a file.
    pub(super) served: Option<BTreeMap<String, String>>,
}

impl Asked {
    pub(super) fn got(&self, key: &str) -> bool {
        self.served.as_ref().is_some_and(|served| served.contains_key(key))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Response {
    Used,
    Refused,
    /// A client started this server, connected to it and returned output successfully.
    ReturnedToParent,
}

/// How a program ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Outcome {
    Passed,
    Failed(i32),
    /// Its reader had seen enough and closed the output.
    Cut,
    /// The registered workload has no complete terminal receipt yet.
    Unproven,
    /// It still runs, or somebody stopped it.
    Open,
}

#[derive(Clone)]
pub(super) struct Command {
    pub(super) occurrence: u64,
    pub(super) environment_sha256: String,
    pub(super) call: Option<String>,
    pub(super) at: SystemTime,
    pub(super) surroundings: Arc<Surroundings>,
    /// Absent when no more of them can come and all have ended.
    programs: Option<Programs>,
    pub(super) processes: Vec<Process>,
    pub(super) end: Option<(SystemTime, End)>,
    /// An expectation belongs only to the root of the registered workload.
    pub(super) workload: Option<ExpectedCase>,
    pub(super) expected: i32,
    pub(super) printed: Printed,
    /// When output of its programs last reached the model.
    pub(super) printed_at: Option<SystemTime>,
    /// When the model last read the file that a detached program writes to.
    pub(super) log_read_at: Option<SystemTime>,
    /// The model sent something to its programs.
    pub(super) got_input: bool,
    /// Files that it wrote with the code of an edited file inside: the key of that one, and the file.
    pub(super) wholes: Vec<(String, super::copies::Staged)>,
}

impl Process {
    pub(super) fn read(details: Arc<ProcessDetails>, parent: Option<usize>, launch: Launch) -> Self {
        Self {
            details,
            parent,
            launch: Arc::new(launch),
            end: None,
            ports: BTreeSet::new(),
            connected: BTreeMap::new(),
            asked: Vec::new(),
            is_followed: false,
        }
    }

    /// Whether what was written at this time was there when the program started.
    pub(super) fn is_after(&self, time: SystemTime) -> bool {
        time <= self.details.started + CLOCK_STEP
    }

    /// Whether it ran at this time.
    pub(super) fn lived_at(&self, time: SystemTime) -> bool {
        self.details.started <= time + CLOCK_STEP && self.end.is_none_or(|(ended, _)| time <= ended + CLOCK_STEP)
    }
}

impl Command {
    pub(super) fn new(call: Option<String>, surroundings: Surroundings) -> Self {
        Self {
            occurrence: super::next_occurrence(),
            environment_sha256: super::environment_sha256(&surroundings),
            call,
            at: SystemTime::now(),
            surroundings: Arc::new(surroundings),
            programs: None,
            processes: Vec::new(),
            end: None,
            workload: None,
            expected: 0,
            printed: Printed::default(),
            printed_at: None,
            log_read_at: None,
            got_input: false,
            wholes: Vec::new(),
        }
    }

    pub(super) fn is(&self, call: &str) -> bool {
        self.call.as_deref() == Some(call)
    }

    pub(super) fn watch(&mut self, programs: Programs) {
        self.programs = Some(programs);
    }

    /// What is needed to read the programs that are new, without holding the command meanwhile.
    pub(super) fn unread(&self) -> Option<Unread> {
        let programs = self.programs.clone()?;
        let known = self.processes.iter().map(|process| Known { details: Arc::clone(&process.details), launch: Arc::clone(&process.launch) });
        Some(Unread { programs, surroundings: Arc::clone(&self.surroundings), known: known.collect() })
    }

    /// Adds the programs that `Unread::read` has found, and how the known ones ended.
    pub(super) fn update(&mut self, found: Found) {
        let Found { ends, processes, first } = found;
        // Somebody else can have been faster.
        let missing = self.processes.len().saturating_sub(first);
        self.processes.extend(processes.into_iter().skip(missing));
        for (process, end) in self.processes.iter_mut().zip(ends) {
            process.end = process.end.or(end);
        }
        self.release();
    }

    fn release(&mut self) {
        if self.end.is_some() && self.processes.iter().all(|process| process.end.is_some()) {
            self.programs = None;
            self.surroundings = Arc::new(Surroundings::empty());
        }
    }

    pub(super) fn ends(&mut self, at: SystemTime, end: End, expected: i32) {
        self.end = Some((at, end));
        self.expected = expected;
        self.release();
    }

    /// The command lines of its programs, as a task runner repeats them.
    pub(super) fn lines(&self) -> Vec<String> {
        let line = |argv: &Vec<String>| argv.join(" ");
        self.processes.iter().map(|process| line(&process.details.argv)).collect()
    }

    pub(super) fn ancestors(&self, index: usize) -> impl Iterator<Item = usize> {
        std::iter::successors(self.processes[index].parent, |index| self.processes[*index].parent)
    }

    pub(super) fn outcome(&self, process: &Process) -> Outcome {
        let root = self.processes.first().is_some_and(|first| std::ptr::eq(first, process));
        if self.workload.is_some() {
            match self.end {
                None | Some((_, End::Stopped)) => return Outcome::Unproven,
                Some((_, End::Failed(code))) if root => return Outcome::Failed(code),
                Some((_, End::Passed)) if root => return match process.end {
                    Some((_, code)) if code == self.expected => Outcome::Passed,
                    Some((_, code)) => Outcome::Failed(code),
                    None => Outcome::Unproven,
                },
                Some((_, End::Passed | End::Failed(_))) => {}
            }
        }
        let Some((at, code)) = process.end else { return Outcome::Open };
        // Windows can report the exit before the host publishes the case expectation.
        if root && self.end.is_none() {
            return Outcome::Unproven;
        }
        // KD4 stops all programs of a command at once.
        let root_end = self.processes.first().and_then(|root| root.end);
        let is_stopped = matches!(self.end, Some((_, End::Stopped))) && root_end.is_some_and(|(root, _)| root <= at + CLOCK_STEP);
        match code {
            code if STOPPED.contains(&code) || (code == 1 && is_stopped) => Outcome::Open,
            0 => Outcome::Passed,
            code if code == PYTHON_CUT && codex_shell_command::launch::is_python_launcher(
                &codex_shell_command::launch::program_name(&process.details.image.to_string_lossy())
            ) || self.printed.is_cut => Outcome::Cut,
            code => Outcome::Failed(code),
        }
    }

    /// Whether the program went on when the command had ended.
    pub(super) fn is_outlived_by(&self, process: &Process) -> bool {
        let root_end = self.processes.first().and_then(|root| root.end).map(|(at, _)| at);
        root_end.or(self.end.map(|(at, _)| at)).is_some_and(|ended| process.end.is_none_or(|(at, _)| at > ended + CLOCK_STEP))
    }

    /// Whether output that reached the model can only be that of this program.
    pub(super) fn shows_output_of(&self, index: usize) -> bool {
        let shell = self.processes.first().and_then(|root| root.launch.shell.as_ref());
        if self.is_outlived_by(&self.processes[index]) || shell.is_some_and(|shell| shell.detaches && index != 0) {
            return self.log_read_at.is_some_and(|at| self.processes[index].details.started <= at);
        }
        let is_related = |other: usize| {
            other == index || self.ancestors(index).any(|ancestor| ancestor == other) || self.ancestors(other).any(|ancestor| ancestor == index)
        };
        let mut others = self.processes.iter().enumerate().filter(|(other, _)| !is_related(*other));
        self.printed.is_something && shell.is_none_or(|shell| !shell.prints_first) && others.all(|(_, other)| other.launch.runs.is_empty())
    }
}

struct Known {
    details: Arc<ProcessDetails>,
    launch: Arc<Launch>,
}

/// The programs of a command that nobody has read yet.
pub(super) struct Unread {
    programs: Programs,
    surroundings: Arc<Surroundings>,
    known: Vec<Known>,
}

pub(super) struct Found {
    ends: Vec<Option<(SystemTime, i32)>>,
    /// The new ones, and the place of the first of them.
    processes: Vec<Process>,
    first: usize,
}

impl Unread {
    /// Reads manifests, scripts and file times.
    pub(super) fn read(self) -> Found {
        let started = (self.programs)();
        let first = self.known.len();
        let mut known = self.known;
        let mut processes = Vec::new();
        for program in started.iter().skip(first) {
            let details = &program.details;
            // An id is used again after its process has ended.
            let is_parent = |other: &Known| other.details.id == details.parent && other.details.started <= details.started;
            let parent = known.iter().rposition(is_parent);
            let parent_launch = parent.map(|parent| &*known[parent].launch);
            let launch = reader::read(details, parent_launch, &self.surroundings);
            let process = Process::read(Arc::clone(details), parent, launch);
            known.push(Known { details: Arc::clone(details), launch: Arc::clone(&process.launch) });
            processes.push(process);
        }
        Found { ends: started.iter().map(|program| program.end).collect(), processes, first }
    }
}
