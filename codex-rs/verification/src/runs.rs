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
mod page;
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
pub use crates::package_above;
pub use launch::Surroundings;
pub use page::has_script;
pub use visit::Visit;
pub use writes::named_code;

use crate::ledger::ExpectedCase;
use command::Command;
use command::Outcome;
use command::Process;
use judge::Case;
use launch::Code;
use launch::Ends;
use launch::Launch;
use launch::Run;
use network::Network;
use program::Sources;
use sha2::Digest;
use sha2::Sha256;
use std::collections::BTreeMap;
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

fn next_occurrence() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

// Preserve a comparable launch after the job owner releases the environment, never its values.
// An agent can recheck what another one ran. Only the id of the thread differs between them.
fn environment_sha256(around: &Surroundings) -> String {
    let is_shared = |name: &str| !name.eq_ignore_ascii_case(codex_protocol::shell_environment::CODEX_THREAD_ID_ENV_VAR);
    let ordered = around.environment.iter().filter(|(name, _)| is_shared(name)).collect::<BTreeMap<_, _>>();
    hex::encode(Sha256::digest(serde_json::json!(ordered).to_string()))
}

/// How a command ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum End {
    Passed,
    Failed(i32),
    /// It was stopped, or its exit code is unknown.
    Stopped,
}

/// Why a command does not count for a file.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, serde::Deserialize, serde::Serialize)]
#[serde(tag = "kind", content = "code", rename_all = "snake_case")]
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
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Evidence {
    /// The program loaded the file itself.
    Loads,
    /// The program was built from it.
    BuiltFrom,
}

/// A process can run several scripts and serve several distinct requests. Neither a
/// Windows PID nor the coarse process start time identifies such an observation.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, serde::Deserialize, serde::Serialize)]
pub struct Occurrence {
    domain: String,
    sequence: u64,
    command: u64,
    process: usize,
    entry: usize,
}

/// One source link, not a claim that the requested result was demonstrated.
#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
pub struct Ran {
    pub path: PathBuf,
    pub command: String,
    pub started: SystemTime,
    pub evidence: Evidence,
    pub observed: SystemTime,
    pub occurrence: Occurrence,
    pub case_sha256: String,
    pub failure: Option<Miss>,
    pub linked_path: Option<PathBuf>,
    /// Bound by the candidate owner to the source it assessed. None for a deletion.
    pub source_sha256: Option<String>,
    pub layout_origin: Option<String>,
    call: Option<String>,
}

impl Ran {
    pub fn owner(&self) -> Option<(&str, &str)> {
        self.call.as_deref()?.split_once('/')
    }

    pub fn covers(&self) -> bool {
        // A response and the server's eventual exit are independent observations.
        matches!(self.failure, None | Some(Miss::ServerExit(_)))
    }

    pub fn order(&self) -> (SystemTime, &Occurrence) {
        (self.observed, &self.occurrence)
    }
}

/// A changed file that no run covers.
#[derive(Clone, Debug)]
pub struct NotRun {
    pub edit: Edit,
    /// The newest command that came close, and why it does not count.
    pub nearest: Option<(String, Miss)>,
    /// The complete call of that command, if it passed on the code from before the last edit.
    pub again: Option<Arc<serde_json::Value>>,
}

#[derive(Default)]
pub struct Judgement {
    pub outcomes: Vec<Ran>,
    pub not_run: Vec<NotRun>,
}

/// The commands of a session and its agents, in the order of their start. Its functions read
/// files, so call them on a blocking thread.
#[derive(Default)]
pub struct Runs {
    commands: Mutex<VecDeque<Command>>,
    network: Mutex<Network>,
    sources: Sources,
    /// What the browser of a tool shows, if its server keeps that up to date.
    open_page: Mutex<Option<visit::Target>>,
}

impl Surroundings {
    fn empty() -> Self {
        Self { environment: Default::default(), call: None, edited: Vec::new(), packages: |_, _, _| None }
    }
}

impl Runs {
    pub fn call_key(thread: codex_protocol::ThreadId, call_id: &str) -> String {
        format!("{thread}/{call_id}")
    }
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

    pub fn launched(&self, call: String, surroundings: Surroundings, case: Option<ExpectedCase>) {
        self.observe_network();
        let mut command = Command::new(Some(call), surroundings);
        command.workload = case;
        self.push(command);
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

    pub fn ended(
        &self, call: &str, text: &str, end: End, expected_case: Option<ExpectedCase>,
        output: &str, changed: Vec<PathBuf>,
    ) {
        let now = SystemTime::now();
        self.collect(Some(call));
        let Some((around, workload)) = self.commands().iter().find(|command| command.is(call))
            .map(|command| (Arc::clone(&command.surroundings), command.workload)) else { return };
        let end = if workload.is_some() && workload != expected_case {
            End::Stopped
        } else {
            end
        };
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
        command.workload = workload.or(expected_case);
        command.ends(now, end, expected_case.map_or(0, |case| case.exit));
        let visits = command.take_visits();
        drop(commands);
        if !visits.is_empty() {
            self.follow(visits, Some(call), output);
        }
    }

    /// The complete call that started this command, where the same call can start it again.
    pub fn same_call(&self, call: &str) -> Option<Arc<serde_json::Value>> {
        self.commands().iter().find(|command| command.is(call))?.surroundings.call.clone()
    }

    pub fn received_input(&self, call: &str) {
        if let Some(command) = self.commands().iter_mut().find(|command| command.is(call)) {
            command.got_input = true;
        }
    }

    /// Browser-tool observations have no job id.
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

    /// None if the caller stopped waiting for it. What was read by then is kept for the next time.
    pub fn judge(&self, edits: Vec<Edit>, is_stopped: &dyn Fn() -> bool) -> Option<Judgement> {
        self.collect(None);
        if edits.is_empty() {
            return Some(Judgement::default());
        }
        let commands = &self.commands().clone();
        let runs = judge::ordered_runs(commands);
        let loadable = edits.iter().filter(|edit| !edit.is_compiled() && !edit.deleted);
        let names: BTreeSet<String> =
            loadable.filter_map(|edit| Some(edit.path.file_name()?.to_string_lossy().into_owned())).collect();
        let mut case = Case::new(commands, &runs, &self.sources, names);
        let mut judgement = Judgement::default();
        for mut edit in edits {
            // The layout of a source changes nothing that it does.
            if let Some(before) = edit.before && commands.iter().any(|command| command.formatted_at(edit.at)) {
                edit.at = before;
            }
            let mut found = linked_runs(&edit, &mut case, is_stopped)?;
            for whole in generated(&edit, &case) {
                for mut ran in linked_runs(&whole, &mut case, is_stopped)?.outcomes {
                    ran.linked_path = Some(ran.path);
                    ran.path = edit.path.clone();
                    found.outcomes.push(ran);
                }
            }
            if !found.outcomes.iter().any(Ran::covers) {
                judgement.not_run.push(NotRun { edit, nearest: found.nearest, again: found.again });
            }
            judgement.outcomes.extend(found.outcomes);
        }
        Some(judgement)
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
fn generated(edit: &Edit, case: &Case<'_>) -> Vec<Edit> {
    let mut generated = Vec::new();
    for command in case.commands.iter().filter(|command| command.at >= edit.at) {
        for (key, path) in &command.wholes {
            if *key == edit.key && let Some(whole) = path.whole(edit)
                && command.end.is_some_and(|(end, _)| whole.at <= end)
            {
                generated.push(whole);
            }
        }
    }
    generated
}

#[derive(Default)]
struct Found {
    outcomes: Vec<Ran>,
    nearest: Option<(String, Miss)>,
    again: Option<Arc<serde_json::Value>>,
}

/// Keep the nearest hint for a missing run separately from actual linked outcomes.
/// A hint, or even a success on another case, cannot erase a failure.
fn linked_runs(edit: &Edit, case: &mut Case<'_>, is_stopped: &dyn Fn() -> bool) -> Option<Found> {
    let mut found = Found::default();
    // Every launch from one folder finds the same copies there.
    let mut staged = BTreeMap::new();
    for started in case.runs.iter().rev() {
        if is_stopped() {
            return None;
        }
        let launch = &started.process.launch;
        let copies = launch.copies.get(&edit.key).into_iter().flatten();
        let copies = copies.filter_map(|copy| staged.entry(copy).or_insert_with(|| copy.of(edit)).clone()).collect::<Vec<_>>();
        for (entry, run) in launch.runs.iter().enumerate().rev() {
            for file in std::iter::once(edit).chain(&copies) {
                let failure = match started.shows(run, file, case) {
                    Some(Ok(())) => match started.command.outcome(started.process) {
                        Outcome::Failed(code) => Some(Miss::ServerExit(code)),
                        _ => None,
                    },
                    Some(Err(miss)) => {
                        if found.nearest.as_ref().is_none_or(|(_, seen)| judge::hint(*seen) < judge::hint(miss)) {
                            found.nearest = Some((run.text.clone(), miss));
                            let passed = matches!(started.command.end, Some((_, End::Passed)));
                            found.again = started.command.surroundings.call.clone()
                                .filter(|_| passed && miss == Miss::Outdated);
                        }
                        match miss {
                            Miss::Failed(_) | Miss::Crashed | Miss::Refused | Miss::ServerExit(_) => Some(miss),
                            _ => continue,
                        }
                    }
                    None => continue,
                };
                let details = &started.process.details;
                let occurrence = Occurrence {
                    domain: codex_protocol::timing::process_clock_domain_id().to_owned(),
                    sequence: started.occurrence(),
                    command: started.command.occurrence,
                    process: started.index,
                    entry,
                };
                // The image names the program, however its command spelled it.
                let invocation = serde_json::json!([
                    details.image.as_os_str().as_encoded_bytes(), details.folder.as_os_str().as_encoded_bytes(),
                    details.argv.get(1..), started.command.environment_sha256, started.command.expected,
                    started.command.workload.map(|workload| workload.case), entry, started.visitor_key(),
                ]);
                let built = edit.is_compiled() && matches!(run.code, Code::Program(_) | Code::Built { .. });
                found.outcomes.push(Ran {
                    path: edit.path.clone(),
                    command: run.text.clone(),
                    started: details.started,
                    observed: started.at(),
                    evidence: if built { Evidence::BuiltFrom } else { Evidence::Loads },
                    occurrence,
                    case_sha256: hex::encode(Sha256::digest(invocation.to_string())),
                    call: started.command.call.clone(),
                    failure,
                    linked_path: (edit.path != file.path).then(|| file.path.clone()),
                    source_sha256: None,
                    layout_origin: None,
                });
                break;
            }
        }
    }
    Some(found)
}
