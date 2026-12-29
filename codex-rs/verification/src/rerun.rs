//! Repeats the session's own commands after the program they ran was rebuilt. The host
//! starts, selects and judges these runs. A result labels the work. It never holds an
//! answer, closes a requirement or depends on the model asking for it.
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

    pub fn text(&self) -> String {
        clip(&self.command.join(" "), MAX_COMMAND_CHARS)
    }
}

/// A direct launch of one program of a repository that the host can reproduce exactly.
#[derive(Clone)]
pub struct Launch {
    pub program: PathBuf,
    pub version: Version,
    pub invocation: Invocation,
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
        first.only_printed && !self.before.same_result(first) && !self.as_last(first)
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

/// One repeat that really ran the rebuilt program.
pub struct Repeated {
    pub program: PathBuf,
    pub text: String,
    /// Absent when it was stopped.
    pub exit_code: Option<i32>,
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
    /// The commands that differed for a worker, by the turn that handed them over. The
    /// answer that the user reads covers the whole tree.
    handed_over: BTreeMap<String, (BTreeSet<String>, Reported)>,
}

impl Programs {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn launched(&self, call: &str, launch: Launch) {
        let mut state = self.state();
        state.launches.push_back((call.to_owned(), launch));
        if state.launches.len() > MAX_LAUNCHES {
            state.launches.pop_front();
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
        let Launch { program: path, version, invocation } = launch;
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

    /// The rows for the model, and what ran of the rebuilt programs.
    pub fn judge(&self, attempts: Vec<Attempt>) -> (Vec<Value>, Vec<Repeated>) {
        let mut state = self.state();
        let mut rows = Vec::new();
        let mut repeated = Vec::new();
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
            // Both actual exits matter, including a failed second run after a success.
            let mut did_more = false;
            for execution in std::iter::once(&first).chain(second.as_ref()) {
                let exit_code = match execution {
                    Ok(outcome) => {
                        did_more |= !outcome.only_printed;
                        Some(outcome.exit_code)
                    }
                    Err(Unfinished::TimedOut(_)) => None,
                    Err(Unfinished::NotRun(_)) => continue,
                };
                repeated.push(Repeated {
                    program: repeat.program.clone(),
                    text: repeat.invocation.text(),
                    exit_code,
                });
            }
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
        (rows, repeated)
    }

    pub fn hand_over(&self, turn: &str, differing: BTreeSet<String>) {
        self.state()
            .handed_over
            .insert(turn.to_owned(), (differing, Reported::default()));
    }

    /// The commands whose newest repeat differed, as far as this turn's finish reports them.
    pub fn differing(&self, turn: &str) -> BTreeSet<String> {
        let mut state = self.state();
        let mut differing = BTreeSet::new();
        state.handed_over.retain(|_, (worker, reported)| {
            let mine = reported.belongs_to(turn);
            if mine {
                differing.extend(worker.iter().cloned());
            }
            mine
        });
        for run in &mut state.tracked {
            if run
                .differs
                .as_mut()
                .is_some_and(|reported| reported.belongs_to(turn))
            {
                differing.insert(run.invocation.text());
            }
        }
        differing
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
