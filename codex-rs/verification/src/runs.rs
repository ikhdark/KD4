//! Retains execution evidence shared by the session and its workers. It can link an edit to
//! a real run, not decide whether that run demonstrated the requested behavior.
mod build;
mod command;
mod copies;
mod crates;
mod edit;
mod judge;
mod launch;
mod libraries;
mod modules;
mod network;
mod output;
mod names;
mod packages;
mod requests;
mod powershell_module;
mod program;
mod outside;
mod reader;
mod script;
mod served;
mod shell;
mod starts;
mod variables;
mod visit;
mod writes;

pub use build::Packages;
pub use edit::Edit;
pub use edit::Layout;
pub use edit::Recorded;
pub use command::Programs;
pub use launch::Surroundings;
pub use visit::Visit;
pub use writes::named_code;

use command::Command;
use command::Outcome;
use command::Process;
use judge::Case;
use judge::Found;
use judge::newest_runs;
use launch::Code;
use launch::Ends;
use launch::Launch;
use launch::Run;
use network::Network;
use program::Program;
use program::Sources;
use std::sync::Arc;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::time::SystemTime;

/// More commands that run something than any session starts between a last edit and its answer.
const MAX_COMMANDS: usize = 1024;

/// How a command ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum End {
    Passed,
    Failed(i32),
    /// It was stopped, or its exit code is unknown.
    Stopped,
}

/// Why a command does not count for a file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Miss {
    /// It ran the code from before the last edit.
    Outdated,
    Failed(i32),
    Crashed,
    /// A successful requesting client observed the server, but the server exited nonzero.
    ServerExit(i32),
    Refused,
    /// It started nothing, because the build before it failed.
    NotBuilt,
    /// It had no result, and nothing used it while it ran.
    Unused,
    /// It handed the file out, but nothing ran it.
    NoBrowser,
    /// It was built with the file, but nothing in it uses the library that holds the file.
    Unreferenced,
    /// It ran, but nothing shows that it used the file.
    Unseen,
}

/// How a run is linked to a file. Neither shows that it reached the changed lines.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Evidence {
    /// The program loaded the file itself.
    Loads,
    /// The program was built from it.
    BuiltFrom,
}

/// A changed file and the newest run that covers it.
#[derive(Clone, Debug)]
pub struct Ran {
    pub path: PathBuf,
    pub command: String,
    pub started: SystemTime,
    pub evidence: Evidence,
}

/// A changed file that no run covers.
#[derive(Clone, Debug)]
pub struct NotRun {
    pub edit: Edit,
    /// The newest command that came close, and why it does not count.
    pub nearest: Option<(String, Miss)>,
}

#[derive(Default)]
pub struct Judgement {
    pub ran: Vec<Ran>,
    pub not_run: Vec<NotRun>,
    /// The newest run of a covered file and how it failed after an earlier one had passed.
    pub failed_last: Option<(String, Miss)>,
}

/// The commands of a session and its agents, in the order of their start. Its functions read
/// files, so call them on a blocking thread.
#[derive(Default)]
pub struct Runs {
    commands: Mutex<VecDeque<Command>>,
    network: Mutex<Network>,
    sources: Mutex<Sources>,
}

impl Surroundings {
    fn empty() -> Self {
        Self { environment: Default::default(), edited: Vec::new(), packages: |_, _, _| None }
    }
}

impl Runs {
    fn commands(&self) -> MutexGuard<'_, VecDeque<Command>> {
        self.commands.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn push(&self, command: Command) {
        let mut commands = self.commands();
        commands.push_back(command);
        if commands.len() > MAX_COMMANDS {
            // A server from the beginning of the work can still be running.
            let ended = commands.iter().position(|command| command.end.is_some());
            commands.remove(ended.unwrap_or_default());
        }
    }

    pub fn launched(&self, call: String, surroundings: Surroundings) {
        self.observe_network();
        self.push(Command::new(Some(call), surroundings));
    }

    pub fn watch(&self, call: &str, programs: Programs) {
        if let Some(command) = self.commands().iter_mut().find(|command| command.is(call)) {
            command.watch(programs);
        }
    }

    /// The host admitted the command but no process started.
    pub fn abandoned(&self, call: &str) {
        self.commands().retain(|command| command.call.as_deref() != Some(call));
    }

    /// Read Windows' job queue and the new programs' files outside the shared lock.
    fn collect(&self, call: Option<&str>) {
        let pending = self.commands().iter()
            .filter(|command| call.is_none_or(|id| command.is(id)))
            .filter_map(|command| Some((command.call.clone()?, command.unread()?)))
            .collect::<Vec<_>>();
        for (id, unread) in pending {
            let found = unread.read();
            if let Some(command) = self.commands().iter_mut().find(|command| command.is(&id)) {
                command.update(found);
            }
        }
    }

    /// Only a live request needs timed observations between job events.
    pub fn refresh(&self, call: &str) -> bool {
        self.collect(Some(call));
        let looking = self.commands().iter().any(|command| command.is(call) && command.end.is_none()
            && command.processes.iter().any(|p| !p.launch.visits.is_empty() && !p.is_followed));
        if looking {
            self.observe_network();
        }
        looking
    }

    pub fn printed(&self, call: &str, output: &str) {
        if let Some(command) = self.commands().iter_mut().find(|command| command.is(call) && command.end.is_none()) {
            command.reads(output);
        }
    }

    pub fn ended(&self, call: &str, text: &str, end: End, expected: i32, output: &str, changed: Vec<PathBuf>) {
        let now = SystemTime::now();
        self.collect(Some(call));
        let Some(around) = self.commands().iter().find(|command| command.is(call))
            .map(|command| Arc::clone(&command.surroundings)) else { return };
        let wholes = if end == End::Passed && !changed.is_empty() {
            copies::wholes(&around.edited, &changed)
        } else {
            Vec::new()
        };
        let mut commands = self.commands();
        if end == End::Passed && !output.trim().is_empty() {
            let text = text.to_lowercase();
            for command in commands.iter_mut() {
                let logs = command.processes.iter().filter_map(|p| p.launch.shell.as_ref()).flat_map(|s| &s.logs);
                if logs.into_iter().any(|file| text.matches(file.as_str()).count() > usize::from(command.is(call))) {
                    command.log_read_at = Some(now);
                }
            }
        }
        let Some(command) = commands.iter_mut().find(|c| c.is(call) && c.end.is_none()) else { return };
        command.wholes = wholes;
        command.reads(output);
        command.ends(now, end, expected);
        let visits = command.take_visits();
        drop(commands);
        if !visits.is_empty() {
            self.follow(visits, Some(call), output);
        }
    }

    pub fn received_input(&self, call: &str) {
        if let Some(command) = self.commands().iter_mut().find(|command| command.is(call)) {
            command.got_input = true;
        }
    }

    /// Native repeats already have an exact executable and an observed exit, not a shell to infer it from.
    pub fn repeated(&self, started: SystemTime, program: &Path, text: String, end: End) {
        if end == End::Stopped {
            return;
        }
        let code = Code::Program(Program::at(program.to_path_buf()));
        self.record(started, program, text, code, end);
    }

    /// External observations (a repeat or a browser tool) have no job id.
    fn record(&self, started: SystemTime, file: &Path, text: String, code: Code, end: End) {
        let mut command = Command::new(None, Surroundings::empty());
        command.at = started;
        let folder = file.parent().unwrap_or(file).to_path_buf();
        let run = Run { place: names::file_key(&folder), text, code, ends: Ends::AsProgram };
        let launch = Launch { runs: vec![run], ..Launch::default() };
        let details = codex_utils_pty::ProcessDetails {
            id: 0, parent: 0, started, image: file.to_path_buf(), argv: Vec::new(), folder,
        };
        let mut process = Process::read(Arc::new(details), None, launch);
        let now = SystemTime::now();
        process.end = Some((now, match end { End::Failed(code) => code, End::Passed => 0, End::Stopped => return }));
        command.processes.push(process);
        command.ends(now, end, 0);
        self.push(command);
    }

    pub fn last_passed(&self) -> Option<String> {
        self.collect(None);
        self.commands().iter().rev().find_map(Command::passed_run)
    }

    pub fn judge(&self, edits: Vec<Edit>) -> Judgement {
        self.collect(None);
        if edits.is_empty() {
            return Judgement::default();
        }
        let commands = &self.commands().clone();
        let runs = judge::ordered_runs(commands);
        let sources = &mut *self.sources.lock().unwrap_or_else(PoisonError::into_inner);
        let loadable = edits.iter().filter(|edit| !edit.is_compiled() && !edit.deleted);
        let names: BTreeSet<String> =
            loadable.filter_map(|edit| Some(edit.path.file_name()?.to_string_lossy().into_owned())).collect();
        let mut case = Case { commands, runs: &runs, sources, names };
        let mut judgement = Judgement::default();
        for mut edit in edits {
            // The layout of a source changes nothing that it does.
            if let Some(before) = edit.before && commands.iter().any(|command| command.formatted_at(edit.at)) {
                edit.at = before;
            }
            let Found { run, nearest } = newest_runs(&edit, &mut case);
            let Some(ran) = run.or_else(|| run_as_part(&edit, &mut case)) else {
                judgement.not_run.push(NotRun { edit, nearest });
                continue;
            };
            judgement.ran.push(ran);
            if let Some((text, miss @ (Miss::Failed(_) | Miss::Crashed | Miss::Refused | Miss::ServerExit(_)))) = nearest {
                judgement.failed_last.get_or_insert((text, miss));
            }
        }
        judgement
    }
}

impl Command {
    fn reads(&mut self, output: &str) {
        let echoed = self.lines();
        self.printed.add(output, &echoed);
        if self.printed.is_something {
            self.printed_at = Some(SystemTime::now());
        }
    }
}

/// A generated file can stand for a source only if it actually contained the code
/// and a subsequent program ran that file.
fn run_as_part(edit: &Edit, case: &mut Case<'_>) -> Option<Ran> {
    let mut generated = Vec::new();
    for command in case.commands.iter().filter(|command| command.at >= edit.at) {
        for (key, path) in &command.wholes {
            if *key == edit.key {
                let whole = Edit::of_file(path.clone(), None);
                if command.end.is_some_and(|(end, _)| whole.at <= end) {
                    generated.push(whole);
                }
            }
        }
    }
    let ran = generated.iter().find_map(|whole| newest_runs(whole, case).run)?;
    Some(Ran { path: edit.path.clone(), ..ran })
}
