//! Repeats the session's own commands after the program they ran was rebuilt, and
//! records whether changed code has run at all. The host starts, selects and
//! judges these runs. A result labels the work. It never holds an answer, closes
//! a requirement or depends on the model asking for it.
use crate::assurance::CommandScope;
use crate::assurance::command_scope;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::SystemTime;

const MAX_PRIOR_DURATION: Duration = Duration::from_secs(5);
const MAX_REPEATS: usize = 6;
const MAX_TRACKED: usize = 48;
const MAX_LAUNCHES: usize = 64;
/// A larger result stays usable by the session but is not kept for comparison.
pub const MAX_OUTPUT_BYTES: usize = 128 * 1024;
const MAX_EXCERPT_CHARS: usize = 400;
const MAX_COMMAND_CHARS: usize = 240;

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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Version {
    pub bytes: u64,
    pub modified: SystemTime,
}

/// Exactly what the session launched, for an identical launch.
#[derive(Clone)]
pub struct Invocation {
    pub command: Vec<String>,
    pub cwd: PathBuf,
    pub environment: Arc<HashMap<String, String>>,
}

impl Invocation {
    /// An address in the arguments means the program may send something, and
    /// sending is not measured. Such a command is never repeated.
    pub fn local(
        command: &[String],
        cwd: &Path,
        environment: &HashMap<String, String>,
    ) -> Option<Self> {
        (!command.iter().any(|arg| arg.contains("://"))).then(|| Self {
            command: command.to_vec(),
            cwd: cwd.to_path_buf(),
            environment: Arc::new(environment.clone()),
        })
    }

    fn same_command(&self, other: &Self) -> bool {
        self.command == other.command && self.cwd == other.cwd
    }

    fn text(&self) -> String {
        clip(&self.command.join(" "), MAX_COMMAND_CHARS)
    }
}

/// One command as the host admitted it.
#[derive(Clone)]
pub struct Launch {
    pub exercise: Exercise,
    pub at: SystemTime,
    /// A built program's file, when it belongs to a repository.
    pub version: Option<Version>,
    /// Present only for a direct launch the host can reproduce exactly.
    pub invocation: Option<Invocation>,
}

impl Launch {
    /// Code at least this new was running. A built program is as old as its file.
    fn code_as_of(&self) -> SystemTime {
        self.version.map_or(self.at, |version| version.modified)
    }
}

#[derive(Clone, Debug)]
pub struct Outcome {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub elapsed: Duration,
    /// Measured: the program wrote nothing except this output and ran no other
    /// program. KD4 has no sandbox, so only such a command is safe to repeat.
    pub only_printed: bool,
}

impl Outcome {
    fn same_result(&self, other: &Self) -> bool {
        self.exit_code == other.exit_code
            && self.stdout == other.stdout
            && self.stderr == other.stderr
    }
}

struct Tracked {
    invocation: Invocation,
    path: PathBuf,
    version: Version,
    /// What the session itself last saw. Every repeat is compared with this.
    outcome: Outcome,
    last_repeat: Option<Outcome>,
    /// The newest program already repeated, with or without a result.
    handled: Option<Version>,
    varies: bool,
    /// Present when the newest repeat differed.
    differs: Option<Reported>,
}

/// One command to run again on the changed program.
#[derive(Clone)]
pub struct Repeat {
    pub invocation: Invocation,
    pub program: PathBuf,
    pub timeout: Duration,
    version: Version,
    before: Outcome,
    last: Option<Outcome>,
}

impl Repeat {
    fn as_last(&self, outcome: &Outcome) -> bool {
        self.last
            .as_ref()
            .is_some_and(|last| last.same_result(outcome))
    }

    /// A second run separates a changed result from one that always varies.
    pub fn needs_second_run(&self, first: &Outcome) -> bool {
        !self.before.same_result(first) && !self.as_last(first)
    }
}

/// Why a repeat has no result.
pub enum Unfinished {
    /// It passed a limit well above its earlier duration and was stopped.
    TimedOut(Duration),
    /// The host could not run it. That says nothing about the work.
    NotRun(String),
}

pub struct Attempt {
    pub repeat: Repeat,
    pub first: Result<Outcome, Unfinished>,
    pub second: Option<Result<Outcome, Unfinished>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Same,
    Changed,
    TimedOut,
    Varies,
    NotRun,
}

/// What a finish still has to say. A worker hands its own to the root agent, so
/// the answer the user reads covers the whole tree.
#[derive(Clone, Default)]
pub struct OpenRuns {
    /// Changed files with the time of their last edit.
    pub edits: BTreeMap<PathBuf, SystemTime>,
    /// Commands whose newest repeat differed.
    pub differing: BTreeSet<String>,
}

/// The turn whose finish reported something. A hook can send that turn back, and
/// its next finish reports it again. A later turn does not.
#[derive(Default)]
struct Reported(Option<String>);

impl Reported {
    fn belongs_to(&mut self, turn: &str) -> bool {
        self.0.get_or_insert_with(|| turn.to_owned()) == turn
    }
}

/// One session's programs. Bounded, in memory and never authority to run anything
/// the session did not already run.
#[derive(Default)]
pub struct Programs(Mutex<State>);

#[derive(Default)]
struct State {
    launches: VecDeque<(String, Launch)>,
    tracked: VecDeque<Tracked>,
    /// Code at least this new has run, or may have run inside a shell.
    code_as_of: Option<SystemTime>,
    /// By the worker turn that handed it over.
    handed_over: BTreeMap<String, (OpenRuns, Reported)>,
}

impl State {
    fn ran(&mut self, code_as_of: SystemTime) {
        self.code_as_of = self.code_as_of.max(Some(code_as_of));
    }
}

impl Programs {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn launched(&self, call: &str, launch: Launch) {
        if launch.exercise == Exercise::None {
            return;
        }
        let mut state = self.state();
        state.launches.push_back((call.to_owned(), launch));
        if state.launches.len() > MAX_LAUNCHES
            && let Some((_, oldest)) = state.launches.pop_front()
        {
            state.ran(oldest.code_as_of());
        }
    }

    /// The host admitted the command but no process started.
    pub fn abandoned(&self, call: &str) {
        self.state().launches.retain(|(id, _)| id != call);
    }

    /// `outcome` is absent when the result was incomplete or too large to compare.
    pub fn settled(&self, call: &str, outcome: Option<Outcome>) {
        let mut state = self.state();
        let Some((_, launch)) = state
            .launches
            .iter()
            .position(|(id, _)| id == call)
            .and_then(|at| state.launches.remove(at))
        else {
            return;
        };
        state.ran(launch.code_as_of());
        let (Exercise::File { path, built: true }, Some(version), Some(invocation)) =
            (launch.exercise, launch.version, launch.invocation)
        else {
            return;
        };
        let earlier = state
            .tracked
            .iter()
            .position(|run| run.invocation.same_command(&invocation))
            .and_then(|at| state.tracked.remove(at));
        let Some(outcome) = outcome.filter(|outcome| outcome.only_printed) else {
            return;
        };
        state.tracked.push_front(Tracked {
            invocation,
            path,
            version,
            outcome,
            last_repeat: None,
            handled: None,
            varies: earlier.is_some_and(|run| run.varies),
            differs: None,
        });
        state.tracked.truncate(MAX_TRACKED);
    }

    /// What to run again for each rebuilt program: the newest command of every
    /// subcommand first, then the next newest. The rest wait for the next build.
    pub fn due(&self, version: impl Fn(&Path) -> Option<Version>) -> Vec<Repeat> {
        let mut versions = BTreeMap::<PathBuf, Option<Version>>::new();
        let mut subcommands = BTreeMap::<(PathBuf, String), usize>::new();
        let mut state = self.state();
        let mut due = Vec::new();
        for run in &mut state.tracked {
            if run.varies || run.outcome.elapsed > MAX_PRIOR_DURATION {
                continue;
            }
            let current = *versions
                .entry(run.path.clone())
                .or_insert_with(|| version(&run.path));
            let Some(version) = current
                .filter(|current| *current != run.version && run.handled.as_ref() != Some(current))
            else {
                continue;
            };
            let first = run.invocation.command.get(1).cloned().unwrap_or_default();
            let newer = subcommands.entry((run.path.clone(), first)).or_default();
            due.push((*newer, version, run));
            *newer += 1;
        }
        due.sort_by_key(|(newer, ..)| *newer);
        for (_, version, run) in due.iter_mut().skip(MAX_REPEATS) {
            run.handled = Some(*version);
        }
        due.truncate(MAX_REPEATS);
        due.into_iter()
            .map(|(_, version, run)| Repeat {
                invocation: run.invocation.clone(),
                program: run.path.clone(),
                timeout: (run.outcome.elapsed * 4)
                    .clamp(Duration::from_secs(2), Duration::from_secs(8)),
                version,
                before: run.outcome.clone(),
                last: run.last_repeat.clone(),
            })
            .collect()
    }

    pub fn judge(&self, attempts: Vec<Attempt>) -> Vec<Value> {
        let mut state = self.state();
        let mut rows = Vec::new();
        for Attempt {
            repeat,
            first,
            second,
        } in attempts
        {
            let mut row = json!({"command":repeat.invocation.text()});
            let verdict = match (&first, &second) {
                (Err(Unfinished::TimedOut(limit)), _) => {
                    row["stopped_after_ms"] = json!(limit.as_millis());
                    row["earlier_ms"] = json!(repeat.before.elapsed.as_millis());
                    Verdict::TimedOut
                }
                (Err(Unfinished::NotRun(reason)), _) => {
                    row["reason"] = clip(reason, MAX_EXCERPT_CHARS).into();
                    Verdict::NotRun
                }
                (Ok(first), _) if repeat.before.same_result(first) => Verdict::Same,
                (Ok(first), _) if repeat.as_last(first) => {
                    row["as_last_repeat"] = true.into();
                    Verdict::Changed
                }
                (Ok(first), Some(Ok(second))) if !first.same_result(second) => Verdict::Varies,
                (Ok(first), second) => {
                    describe(&mut row, &repeat.before, first);
                    if !matches!(second, Some(Ok(_))) {
                        row["seen_once"] = true.into();
                    }
                    Verdict::Changed
                }
            };
            row["result"] = json!(verdict);
            if verdict != Verdict::NotRun {
                state.ran(repeat.version.modified);
            }
            let did_more = first.as_ref().is_ok_and(|outcome| !outcome.only_printed);
            if did_more {
                row["did_more_than_print"] = true.into();
            }
            rows.push(row);
            let Some(at) = state
                .tracked
                .iter()
                .position(|run| run.invocation.same_command(&repeat.invocation))
            else {
                continue;
            };
            let run = &mut state.tracked[at];
            run.handled = Some(repeat.version);
            // It was safe to repeat before this change, and no longer is.
            run.varies |= verdict == Verdict::Varies || did_more;
            run.differs =
                matches!(verdict, Verdict::Changed | Verdict::TimedOut).then(Reported::default);
            if let Ok(outcome) = first {
                run.last_repeat = Some(outcome);
            }
        }
        rows
    }

    /// Keep only files edited after the newest code that has run. A command that
    /// has not finished may be running any of them.
    pub fn retain_not_run(&self, edits: &mut BTreeMap<PathBuf, SystemTime>) {
        let state = self.state();
        let running = state.launches.iter().map(|(_, launch)| launch.code_as_of());
        let seen = running.chain(state.code_as_of).max();
        edits.retain(|_, edited| seen.is_none_or(|seen| *edited > seen));
    }

    pub fn hand_over(&self, turn: &str, open: OpenRuns) {
        self.state()
            .handed_over
            .insert(turn.to_owned(), (open, Reported::default()));
    }

    /// Everything this turn's finish has to report.
    pub fn open(&self, turn: &str) -> OpenRuns {
        let mut state = self.state();
        let mut open = OpenRuns::default();
        state.handed_over.retain(|_, (worker, reported)| {
            let mine = reported.belongs_to(turn);
            if mine {
                open.edits.extend(worker.edits.clone());
                open.differing.extend(worker.differing.clone());
            }
            mine
        });
        for run in &mut state.tracked {
            if run
                .differs
                .as_mut()
                .is_some_and(|reported| reported.belongs_to(turn))
            {
                open.differing.insert(run.invocation.text());
            }
        }
        open
    }
}

fn describe(row: &mut Value, before: &Outcome, after: &Outcome) {
    if before.exit_code != after.exit_code {
        row["exit_code"] = json!({"before":before.exit_code,"after":after.exit_code});
    }
    for (name, old, new) in [
        ("stdout", &before.stdout, &after.stdout),
        ("stderr", &before.stderr, &after.stderr),
    ] {
        if old != new {
            let line = old
                .lines()
                .zip(new.lines())
                .take_while(|(a, b)| a == b)
                .count();
            let from = |text: &str| {
                let rest = text.lines().skip(line).collect::<Vec<_>>().join("\n");
                clip(&rest, MAX_EXCERPT_CHARS)
            };
            row[name] =
                json!({"first_different_line":line + 1,"before":from(old),"after":from(new)});
        }
    }
}

fn clip(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}
