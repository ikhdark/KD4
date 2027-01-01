//! Compares actual, independently admitted executions. A stale file, output
//! match or prior success is never launch authority. This advisory never holds
//! an answer or closes a requirement.
use crate::ledger::ExpectedCase;
use codex_utils_pty::pipe::StreamDigest;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;
use std::time::SystemTime;

const MAX_PRIOR_DURATION: Duration = Duration::from_secs(5);
const MAX_REPEATS: usize = 6;
const MAX_TRACKED: usize = 48;
const MAX_LAUNCHES: usize = 64;
const MAX_EXCERPT_CHARS: usize = 400;
const MAX_COMMAND_CHARS: usize = 240;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Version {
    pub bytes: u64,
    pub modified: SystemTime,
}

/// Bound to a direct launch. There is deliberately no replayable environment.
#[derive(Eq, PartialEq)]
pub struct Invocation {
    command: Vec<String>,
    cwd: PathBuf,
    environment_hash: String,
}

impl Invocation {
    pub fn local(
        command: &[String],
        cwd: &Path,
        environment_hash: impl FnOnce() -> String,
    ) -> Option<Self> {
        (!command.iter().any(|arg| arg.contains("://"))).then(|| Self {
            command: command.to_vec(),
            cwd: cwd.to_path_buf(),
            environment_hash: environment_hash(),
        })
    }

    fn text(&self) -> String {
        clip(&self.command.join(" "), MAX_COMMAND_CHARS)
    }
}

pub struct Launch {
    pub program: PathBuf,
    pub version: Version,
    pub invocation: Invocation,
    pub epoch: u64,
}

pub struct Outcome {
    exit_code: i32,
    elapsed: Duration,
    streams: [StreamDigest; 2],
    /// A filter for noisy ordinary commands, never a claim of isolation.
    print_counters_match: bool,
    excerpts: [String; 2],
}

impl Outcome {
    pub fn new(
        exit_code: i32,
        elapsed: Duration,
        streams: [StreamDigest; 2],
        retained: [&[u8]; 2],
        print_counters_match: bool,
    ) -> Self {
        let excerpts = retained.map(|bytes| {
            let prefix = &bytes[..bytes.len().min(4 * MAX_EXCERPT_CHARS)];
            clip(&String::from_utf8_lossy(prefix), MAX_EXCERPT_CHARS)
        });
        Self { exit_code, elapsed, streams, excerpts, print_counters_match }
    }

    fn same_result(&self, other: &Self) -> bool {
        self.exit_code == other.exit_code && self.streams == other.streams
    }
}

struct Observation {
    call: String,
    outcome: Option<Outcome>,
}

impl Observation {
    fn evidence(&self, expected: Option<i32>) -> Value {
        let Some(result) = &self.outcome else {
            return json!({"call_id":self.call,"complete":false});
        };
        let stream = |s: StreamDigest| json!({"bytes":s.bytes,"sha256":hex::encode(s.sha256)});
        json!({
            "call_id":self.call, "complete":true, "exit_code":result.exit_code,
            "print_counters_match":result.print_counters_match,
            "exit_matched":expected.map(|exit| result.exit_code == exit),
            "stdout":stream(result.streams[0]), "stderr":stream(result.streams[1]),
        })
    }
}

/// Compare the first fresh execution to the preceding observation. A second
/// execution is evidence only if the regular command owner actually ran it.
struct Tracked {
    turn: String,
    launch: Launch,
    case: Option<ExpectedCase>,
    before: Option<Observation>,
    first: Observation,
    second: Option<Observation>,
    pending: bool,
    stale: bool,
}

impl Tracked {
    fn current(&self, turn: &str, epoch: u64) -> bool {
        self.turn == turn && self.launch.epoch == epoch
    }

    fn verdict(&self) -> Verdict {
        let Some(first) = &self.first.outcome else { return Verdict::Unknown };
        if let Some(second) = &self.second {
            let Some(after) = &second.outcome else { return Verdict::Unknown };
            if !first.same_result(after) {
                return Verdict::Varies;
            }
        }
        match &self.before {
            Some(previous) => match &previous.outcome {
                None => Verdict::Unknown,
                Some(before) if !before.same_result(first) => Verdict::Changed,
                Some(_) => Verdict::Same,
            },
            None => Verdict::Same,
        }
    }

    fn row(&self, verdict: Verdict) -> Value {
        let expected = self.case.map(|case| case.exit);
        let mut row = json!({
            "command":self.launch.invocation.text(), "result":verdict,
            "expected_exit":expected,
        });
        if verdict == Verdict::NotRun {
            row["last_call_id"] = json!(self.second.as_ref().unwrap_or(&self.first).call);
            return row;
        }
        row["first"] = self.first.evidence(expected);
        if let Some(before) = &self.before {
            row["before"] = before.evidence(expected);
        }
        if let Some(second) = &self.second {
            row["second"] = second.evidence(expected);
        }
        let pair = match verdict {
            Verdict::Changed => self.before.as_ref().map(|before| (before, &self.first)),
            Verdict::Varies => self.second.as_ref().map(|second| (&self.first, second)),
            _ => None,
        };
        if let Some((a, b)) = pair
            && let (Some(old), Some(new)) = (&a.outcome, &b.outcome)
        {
            for (i, name) in ["stdout", "stderr"].into_iter().enumerate() {
                if old.streams[i] != new.streams[i] {
                    row[name] = json!({"before":old.excerpts[i],"after":new.excerpts[i]});
                }
            }
        }
        row
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Same,
    Changed,
    Unknown,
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

/// Session-local, bounded and never used to dispatch a command.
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

    pub fn take_launch(&self, call: &str) -> Option<Launch> {
        let mut state = self.state();
        let at = state.launches.iter().position(|(id, _)| id == call)?;
        Some(state.launches.remove(at)?.1)
    }

    pub fn settled(
        &self,
        turn: &str,
        call: &str,
        launch: Launch,
        case: Option<ExpectedCase>,
        outcome: Option<Outcome>,
    ) {
        let mut state = self.state();
        let earlier = state.tracked.iter().position(|run| {
            run.current(turn, launch.epoch) && run.launch.program == launch.program
                && run.launch.invocation == launch.invocation && run.case == case
        }).and_then(|at| state.tracked.remove(at));
        let observed = Observation { call: call.to_owned(), outcome };
        let run = match earlier {
            Some(mut run) if run.launch.version == launch.version
                && (run.before.is_some() || case.is_some()) =>
            {
                // A later matching round cannot erase a differing or incomplete one.
                if run.second.is_some() && matches!(run.verdict(), Verdict::Varies | Verdict::Unknown) {
                    state.tracked.push_front(run);
                    return;
                }
                run.second = Some(observed);
                run.pending = true;
                run.stale = false;
                run
            }
            previous => {
                let before = previous.filter(|run| run.launch.version != launch.version)
                    .map(|run| run.second.unwrap_or(run.first));
                if before.is_none() && case.is_none()
                    && observed.outcome.as_ref().is_some_and(|o| {
                        !o.print_counters_match || o.elapsed > MAX_PRIOR_DURATION
                    })
                {
                    return;
                }
                Tracked {
                    turn: turn.to_owned(), launch, case, pending: before.is_some(), before,
                    first: observed, second: None, stale: false,
                }
            }
        };
        state.tracked.push_front(run);
        state.tracked.truncate(MAX_TRACKED);
    }

    /// Never inspect paths left by another task or a superseded user intent.
    pub fn paths(&self, turn: &str, epoch: u64) -> BTreeSet<PathBuf> {
        self.state().tracked.iter().filter(|run| run.current(turn, epoch) && !run.stale)
            .map(|run| run.launch.program.clone()).collect()
    }

    pub fn rows(
        &self,
        turn: &str,
        epoch: u64,
        versions: &BTreeMap<PathBuf, Option<Version>>,
    ) -> Vec<Value> {
        let mut state = self.state();
        let State { launches, tracked, .. } = &mut *state;
        let mut subcommands = BTreeMap::new();
        let mut due = Vec::new();
        for run in tracked {
            if !run.current(turn, epoch) || run.stale {
                continue;
            }
            let Some(current) = versions.get(&run.launch.program) else { continue };
            let stale = *current != Some(run.launch.version) && !launches.iter().any(|(_, active)| {
                active.epoch == epoch && active.invocation == run.launch.invocation
            });
            if !run.pending && !stale {
                continue;
            }
            let first = run.launch.invocation.command.get(1).cloned().unwrap_or_default();
            let newer = subcommands.entry((run.launch.program.clone(), first)).or_insert(0usize);
            due.push((*newer, run, stale));
            *newer += 1;
        }
        due.sort_by_key(|(newer, ..)| *newer);
        let mut rows = Vec::new();
        for (_, run, stale) in due.into_iter().take(MAX_REPEATS) {
            if run.pending {
                rows.push(run.row(run.verdict()));
                run.pending = false;
            }
            if stale {
                rows.push(run.row(Verdict::NotRun));
                run.stale = true;
            }
        }
        rows
    }
    pub fn hand_over(&self, turn: &str, differing: BTreeSet<String>) {
        self.state()
            .handed_over
            .insert(turn.to_owned(), (differing, Reported::default()));
    }

    /// The commands whose newest repeat differed, as far as this turn's finish reports them.
    pub fn differing(&self, turn: &str, epoch: u64) -> BTreeSet<String> {
        let mut state = self.state();
        let mut differing = BTreeSet::new();
        state.handed_over.retain(|_, (worker, reported)| {
            let mine = reported.belongs_to(turn);
            if mine {
                differing.extend(worker.iter().cloned());
            }
            mine
        });
        for run in &state.tracked {
            if run.current(turn, epoch) && !run.stale && run.verdict() == Verdict::Changed {
                differing.insert(run.launch.invocation.text());
            }
        }
        differing
    }
}

fn clip(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}
