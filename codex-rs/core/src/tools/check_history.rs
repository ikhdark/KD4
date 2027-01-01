//! Owns what is known about the runs of each build, check and test: when it last passed, on which
//! files, and how each later failure of it compares.

mod passes;
mod report;
mod suspects;

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::time::Duration;
use std::time::SystemTime;

use codex_command_analysis::checks::CommandChecks;
use codex_command_analysis::failure::Failure;
use codex_command_analysis::failure::read_failure;
use codex_git_utils::Snapshots;
use codex_git_utils::Taken;
use codex_git_utils::Tree;
use codex_protocol::models::ResponseItem;
use codex_shell_command::launch::LaunchContents;
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::future::Shared;
use tokio::sync::OnceCell;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::context::AdditionalContextUserFragment;
use crate::session::session::Session;
use passes::Pass;
pub(crate) use suspects::Author;
pub(crate) use suspects::Role;
pub(crate) use suspects::Suspect;
pub(crate) use suspects::Suspects;

const NOTICE: &str = "check_history";
const MAX_RUNS: usize = 64;
/// The errors of a failed run are at its end.
const MAX_OUTPUT_BYTES: usize = 1024 * 1024;
/// How long the next request waits for a comparison. Later ones go with a later request.
const REPORT_WAIT: Duration = Duration::from_secs(3);
/// A checkout that Git cannot read in reasonable time stays without snapshots for the session.
const MAX_SNAPSHOT_FAILURES: u8 = 2;
const SLOW_SNAPSHOT: Duration = Duration::from_secs(20);

/// Kept for the session: a check can be repaired over several turns.
#[derive(Default)]
struct History(Mutex<State>);

#[derive(Default)]
struct State {
    launches: u64,
    /// Whether a notice has said what the helpers do.
    helpers_explained: bool,
    running: BTreeMap<String, Launch>,
    runs: VecDeque<Arc<Run>>,
    /// Each with whether a request has already waited for it.
    reports: Vec<(JoinHandle<Option<String>>, bool)>,
}

impl History {
    fn of(session: &Session) -> Arc<Self> {
        session.session_extension_data().get_or_init(Self::default)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The snapshots of the checkouts that this session works in.
#[derive(Default)]
struct Checkouts(Mutex<HashMap<PathBuf, Checkout>>);

#[derive(Clone, Default)]
struct Checkout {
    snapshots: Option<Snapshots>,
    failures: u8,
}

impl Checkouts {
    fn take(&self, home: &Path, root: &Path) -> Option<(Snapshots, Taken)> {
        let known = self.0.lock().unwrap_or_else(PoisonError::into_inner).get(root).cloned().unwrap_or_default();
        if known.failures >= MAX_SNAPSHOT_FAILURES {
            return None;
        }
        let started = Instant::now();
        // Not under the lock: another checkout need not wait for this one.
        let taken = known.snapshots.map_or_else(|| Snapshots::open(home, root), Ok)
            .and_then(|snapshots| snapshots.take().map(|taken| (snapshots, taken)));
        let mut checkouts = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let checkout = checkouts.entry(root.to_path_buf()).or_default();
        match taken {
            Ok((snapshots, taken)) => {
                // Every user of a checkout has to share one of them, which takes one snapshot at a time.
                let shared = checkout.snapshots.get_or_insert(snapshots).clone();
                checkout.failures = if started.elapsed() > SLOW_SNAPSHOT { checkout.failures + 1 } else { 0 };
                Some((shared, taken))
            }
            Err(error) => {
                checkout.failures += 1;
                tracing::warn!(%error, root = %root.display(), "no snapshot of this checkout");
                None
            }
        }
    }
}

/// The files when a check started.
#[derive(Clone)]
pub(crate) struct Moment {
    pub(crate) snapshots: Snapshots,
    pub(crate) tree: Tree,
    /// The newest edit on record at that time.
    pub(crate) position: i64,
    /// Files written after that, before the snapshot was complete. Their content at the start is unknown.
    unsettled: Vec<String>,
}

type SharedMoment = Shared<BoxFuture<'static, Option<Moment>>>;

/// The one command of a launch that can run again by itself.
#[derive(Clone)]
pub(crate) struct Work {
    pub(crate) argv: Vec<String>,
    pub(crate) directory: PathBuf,
    pub(crate) env: HashMap<String, String>,
}

impl Work {
    fn of(contents: &LaunchContents, cwd: &Path, root: &Path, env: &HashMap<String, String>) -> Option<Self> {
        let work = contents.single_work()?;
        // A word that the shell computes has no value here.
        let is_literal = |word: &String| !word.contains(['$', '`', '%']);
        let directory = work.place.directory(cwd);
        let can_repeat = work.class.is_check() && work.input.is_none() && !work.place.managed
            && work.argv.iter().all(is_literal) && directory.starts_with(root);
        let mut env = env.clone();
        for selected in &work.place.selected {
            let (name, value) = selected.split_once('=').filter(|_| is_literal(selected))?;
            env.insert(name.to_owned(), value.to_owned());
        }
        can_repeat.then(|| Self { argv: work.argv.clone(), directory, env })
    }
}

/// A build, check or test command as it was launched.
pub(crate) struct Launch {
    number: u64,
    pub(crate) call_id: String,
    pub(crate) command: String,
    checks: CommandChecks,
    pub(crate) root: PathBuf,
    pub(crate) work: Option<Work>,
    at: SystemTime,
    /// Only Code Mode has the helpers that a report can name.
    has_helpers: bool,
    moment: SharedMoment,
}

/// A launch and how it ended.
pub(crate) struct Run {
    pub(crate) launch: Launch,
    /// `None` if it passed.
    pub(crate) failure: Option<Failure>,
    /// What its output says if no problem could be read from it.
    pub(crate) unread: Option<String>,
    /// Every path that its output names, also in notes.
    mentioned: Vec<String>,
    ended: SystemTime,
    suspects: OnceCell<Option<Arc<Suspects>>>,
}

impl Run {
    /// What changed since the check last passed, if that is known.
    pub(crate) async fn suspects(&self, session: &Session) -> Option<Arc<Suspects>> {
        self.suspects.get_or_init(async || {
            let pass = last_pass(session, self).await?;
            Suspects::find(session, self, pass).await.map(Arc::new)
        }).await.clone()
    }

    pub(crate) async fn moment(&self) -> Option<Moment> {
        self.launch.moment.clone().await
    }

    /// Whether a pass of this one answers for the other one.
    fn covers(&self, other: &Launch) -> bool {
        self.launch.root == other.root && self.launch.checks.covers(&other.checks)
    }

    /// The files written after it started and before it ended, or before its snapshot was complete.
    /// Nobody knows which content it read.
    async fn unsettled(&self, moment: &Moment) -> BTreeSet<String> {
        let (snapshots, while_it_ran) = (moment.snapshots.clone(), self.launch.at..=self.ended);
        let after = tokio::task::spawn_blocking(move || snapshots.take()).await;
        let mut unsettled = moment.unsettled.iter().cloned().collect::<BTreeSet<_>>();
        if let Ok(Ok(after)) = after {
            unsettled.extend(after.written(while_it_ran).cloned());
        }
        unsettled
    }
}

pub(crate) struct Launching<'a> {
    pub(crate) call_id: &'a str,
    pub(crate) command: String,
    pub(crate) checks: &'a CommandChecks,
    pub(crate) contents: &'a LaunchContents,
    pub(crate) cwd: &'a Path,
    pub(crate) env: &'a HashMap<String, String>,
    pub(crate) nested: bool,
}

/// Starts to read the files that the check is about to read. It does not hold up the check.
pub(crate) async fn launching(session: &Session, home: &Path, launching: Launching<'_>) {
    let Launching { call_id, command, checks, contents, cwd, env, nested } = launching;
    let Some(root) = codex_git_utils::get_git_repo_root(cwd) else { return };
    if root.starts_with(codex_git_utils::snapshots_folder(home)) {
        // A check in the private copy says nothing about the checkout.
        return;
    }
    // Only now: a later position would hide an edit made while the snapshot is taken.
    let at = SystemTime::now();
    let Some(position) = crate::tools::handlers::workspace::position(home).await else { return };
    let checkouts = session.session_extension_data().get_or_init(Checkouts::default);
    let moment = {
        let (home, root) = (home.to_path_buf(), root.clone());
        async move {
            static REMOVE_UNUSED: std::sync::Once = std::sync::Once::new();
            let (snapshots, taken) = tokio::task::spawn_blocking(move || {
                REMOVE_UNUSED.call_once(|| codex_git_utils::remove_unused_snapshots(&home));
                checkouts.take(&home, &root)
            }).await.ok()??;
            let unsettled = taken.written(at..=SystemTime::now()).cloned().collect();
            Some(Moment { snapshots, tree: taken.tree, position, unsettled })
        }.boxed().shared()
    };
    tokio::spawn(moment.clone());
    let history = History::of(session);
    let mut state = history.lock();
    state.launches += 1;
    let launch = Launch {
        number: state.launches,
        call_id: call_id.to_owned(),
        command,
        checks: checks.clone(),
        work: Work::of(contents, cwd, &root, env),
        root,
        at,
        has_helpers: nested,
        moment,
    };
    state.running.insert(call_id.to_owned(), launch);
}

/// A launch that was refused or did not start has no end.
pub(crate) fn not_started(session: &Session, call_id: &str) {
    History::of(session).lock().running.remove(call_id);
}

/// `passed` is `None` if the run has no result of its own, for example because it was stopped.
pub(crate) async fn ended(
    session: &Arc<Session>, call_id: &str, passed: Option<bool>, exit_code: Option<i32>, output: &[u8],
) {
    let history = History::of(session);
    let Some(launch) = history.lock().running.remove(call_id) else { return };
    let Some(passed) = passed else { return };
    let ended = SystemTime::now();
    let (failure, unread, mentioned) = if passed {
        (None, None, Vec::new())
    } else {
        let output = output[output.len().saturating_sub(MAX_OUTPUT_BYTES)..].to_vec();
        let read = tokio::task::spawn_blocking(move || {
            let text = crate::tools::context::strip_ansi_sequences(&String::from_utf8_lossy(&output));
            let failure = read_failure(&text, exit_code);
            let unread = failure.problems.is_empty().then(|| unread_output(&text));
            (Some(failure), unread, suspects::mentioned_paths(&text))
        });
        let Ok(read) = read.await else { return };
        read
    };
    let run = Arc::new(Run { launch, failure, unread, mentioned, ended, suspects: OnceCell::new() });
    {
        let mut state = history.lock();
        state.runs.push_back(Arc::clone(&run));
        if state.runs.len() > MAX_RUNS {
            state.runs.pop_front();
        }
    }
    let session = Arc::clone(session);
    if passed {
        tokio::spawn(async move { passes::remember(&session, &run).await });
    } else {
        let report = tokio::spawn(async move { report::build(&session, &run).await });
        history.lock().reports.push((report, false));
    }
}

/// A hash of the output without line numbers, to tell two outputs apart in which nothing was recognized.
pub(crate) fn unread_output(text: &str) -> String {
    crate::tool_history::sha256(crate::tools::context::normalize_tool_failure_text(text.trim()).as_bytes())
}

/// Whether this is the first time.
fn explain_helpers(session: &Session) -> bool {
    !std::mem::replace(&mut History::of(session).lock().helpers_explained, true)
}

/// The failed run that a call names, or else the newest one.
pub(crate) fn failed_run(session: &Session, call_id: Option<&str>) -> Option<Arc<Run>> {
    History::of(session).lock().runs.iter().rev()
        .filter(|run| run.failure.is_some())
        .find(|run| call_id.is_none_or(|call_id| run.launch.call_id == call_id))
        .cloned()
}

async fn last_pass(session: &Session, failed: &Run) -> Option<Pass> {
    let own = History::of(session).lock().runs.iter().rev()
        .find(|run| run.failure.is_none() && run.launch.number < failed.launch.number && run.covers(&failed.launch))
        .cloned();
    let own = match own {
        Some(run) => run.moment().await.map(|moment| Pass::by(session, &run.launch, moment)),
        None => None,
    };
    let recorded = passes::latest(failed).await;
    match (own, recorded) {
        (Some(own), Some(recorded)) => Some(if recorded.at > own.at { recorded } else { own }),
        (own, recorded) => own.or(recorded),
    }
}

/// The failures of the same check since it last passed in this session, oldest first. The last one is `failed`.
fn failures_in_a_row(session: &Session, failed: &Arc<Run>) -> Vec<Arc<Run>> {
    let history = History::of(session);
    let state = history.lock();
    let mut row = Vec::new();
    for run in state.runs.iter().rev().filter(|run| run.launch.number <= failed.launch.number) {
        if run.covers(&failed.launch) {
            if run.failure.is_none() {
                break;
            }
            row.push(Arc::clone(run));
        }
    }
    row.reverse();
    row
}

/// What the failed runs since the last request say beyond their output.
pub(crate) async fn take_notices(session: &Session) -> Vec<ResponseItem> {
    let Some(history) = session.session_extension_data().get::<History>() else { return Vec::new() };
    let reports = std::mem::take(&mut history.lock().reports);
    let now = Instant::now();
    let (mut notices, mut late) = (Vec::new(), Vec::new());
    for (mut report, was_awaited) in reports {
        let deadline = if was_awaited { now } else { now + REPORT_WAIT };
        match tokio::time::timeout_at(deadline, &mut report).await {
            Ok(report) => notices.extend(report.ok().flatten()
                .filter(|text| !AdditionalContextUserFragment::value_requires_recovery(text))
                .map(|text| AdditionalContextUserFragment::runtime_notice(NOTICE, &text))),
            Err(_) => late.push((report, true)),
        }
    }
    history.lock().reports.extend(late);
    notices
}
