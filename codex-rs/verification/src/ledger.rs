//! In-process binding of an armed case to the original command's terminal
//! observation. Neither submitted JSON, a recorded run nor a shell exit
//! can manufacture it. A cell receives only its own original observation.
mod launch;
mod native;

use self::launch::ExpectedLaunch;
use self::native::Native;
use crate::FeatureStatus;
use crate::workload::IncompleteKind;
use crate::workload::Launch;
use crate::workload::Observation;
use crate::workload::Session;
use crate::workload::WorkloadSettlement;
use crate::workload::build::BuildBinding;
use crate::workload::build::Prerequisite;
use crate::workload::identity::Identity;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::time::Instant;
use tokio::sync::Notify;

/// Bound terminal review projections independently of the full workload receipt.
const MAX_REVIEW_ITEMS: usize = 64;
const MISSING_LAUNCH_CONTEXT: &str = "missing native launch context";
const CLOSED_SESSION: &str = "closed verification session";
const COMMAND_ALREADY_OBSERVED: &str = "the original command already has an observer";
const AMBIGUOUS_INVOCATION: &str = "ambiguous or modified workload invocation";
const REPEATED_TERMINAL: &str = "ambiguous repeated launch";
const UNRECHECKED_NATIVE_CASES: &str = "Failed native cases still need a comparable recheck:";
const UNRECHECKED_NATIVE_RECIPES: &str = "Unmet native workload coverage still needs a comparable recheck:";
const NATIVE_INTERRUPTION: &str = "Verification did not settle:";
const NATIVE_GAP_RECOVERY: &str = concat!(
    "Inspect the listed command routes as read-only historical evidence. ",
    "Resume only an original owner-issued live handle, if available; do not restart an unsettled launch. ",
    "This ledger does not retain a replayable comparable recipe. A historical command alone cannot reestablish its workload, input bindings, or authorization.",
);

/// The case of a registered workload that one launch belongs to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExpectedCase {
    pub exit: i32,
    /// With the digests of the declared inputs and the launch policy: two launches that
    /// agree in it have to give the same result.
    pinned: Identity,
    /// Without them, as this ledger names a case: a run after a fix settles the failure before it.
    pub(crate) case: Identity,
}

#[derive(Default)]
pub struct Ledger(Mutex<Inner>);

/// The dispatch owner receives cell closure even when the host dies and no
/// terminal packet reaches the observer. Never extend the authoring turn.
#[derive(Default)]
pub struct CellBinding(Weak<Ledger>);

impl CellBinding {
    /// Register after arming. If closure won the race, retire the new arm
    /// immediately rather than recreating a dispatch entry for a dead cell.
    pub fn register(open: Option<&mut Self>, cell: &str, owner: &Arc<Ledger>) {
        let Some(binding) = open else {
            owner.close_cell(cell);
            return;
        };
        let next = Arc::downgrade(owner);
        if !binding.0.ptr_eq(&next) {
            binding.close(cell);
            binding.0 = next;
        }
    }

    pub fn close(&mut self, cell: &str) {
        if let Some(owner) = std::mem::take(&mut self.0).upgrade() {
            owner.close_cell(cell);
        }
    }
}

#[derive(Default)]
struct Inner {
    armed: BTreeMap<String, Armed>,
    finished: BTreeMap<String, Value>,
    latest: BTreeMap<String, Latest>,
    interrupted_builds: Vec<InterruptedBuild>,
    build_interruptions: u64,
    native: Native,
}

impl Inner {
    fn interrupt(&mut self, cell: &str) -> Option<Job> {
        let armed = self.armed.remove(cell)?;
        let interrupted = match armed.attempt {
            Attempt::Case(run) => {
                self.native.finish(
                    run, WorkloadSettlement::Incomplete(IncompleteKind::Interrupted), armed.call.as_deref(),
                );
                Latest::InterruptedWorkload
            }
            Attempt::Build { key, .. } => {
                self.build_interruptions += 1;
                self.interrupted_builds.push(InterruptedBuild {
                    key,
                    context: armed.context,
                    sequence: self.build_interruptions,
                    feature: armed.feature.clone(),
                    original_call_id: armed.call,
                });
                Latest::InterruptedBuild
            }
        };
        self.latest.insert(armed.feature, interrupted);
        armed.ready.notify_one();
        armed.job
    }
}

struct InterruptedBuild {
    key: Identity,
    context: Option<Identity>,
    sequence: u64,
    feature: String,
    original_call_id: Option<String>,
}

/// Display status of the most recently settled attempt under a label.
#[derive(PartialEq, Eq)]
enum Latest {
    InterruptedBuild,
    InterruptedWorkload,
    Finished(FeatureStatus),
}

impl Latest {
    fn as_str(&self) -> &'static str {
        match self {
            Self::InterruptedBuild | Self::InterruptedWorkload => IncompleteKind::Interrupted.as_str(),
            Self::Finished(status) => status.as_str(),
        }
    }

    fn unverified(&self) -> bool {
        matches!(self, Self::Finished(status) if *status != FeatureStatus::Verified)
    }
}

#[derive(Clone, Copy)]
enum Unfinished {
    Pending,
    Settled(IncompleteKind),
}

impl Unfinished {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Settled(kind) => kind.as_str(),
        }
    }
}

/// Feature names are caller text. Keep a completion notice short.
fn short(name: &str) -> String {
    name.chars().take(80).collect()
}

fn listed(mut items: impl Iterator<Item = String>) -> Option<String> {
    let shown = items.by_ref().take(4).collect::<Vec<_>>().join(", ");
    match items.count() {
        _ if shown.is_empty() => None,
        0 => Some(shown),
        more => Some(format!("{shown} and {more} more")),
    }
}

pub(crate) enum Job {
    Case(Session),
    Build(Prerequisite),
}

impl Job {
    fn feature(&self) -> &str {
        match self {
            Self::Case(session) => session.feature(),
            Self::Build(build) => &build.feature,
        }
    }
}

/// The job leaves the ledger during async collection; its identity must not.
enum Attempt {
    Case(native::Run),
    Build { key: Identity, prior_interruptions: u64 },
}

enum Capture {
    Waiting,
    Ready(Result<Observation, String>),
    Collected,
    Invalidated(&'static str),
}

impl Capture {
    fn take_ready(&mut self) -> Option<Result<Observation, String>> {
        match std::mem::replace(self, Self::Collected) {
            Self::Ready(result) => Some(result),
            previous => {
                *self = previous;
                None
            }
        }
    }
}

struct Armed {
    feature: String,
    attempt: Attempt,
    since: Instant,
    job: Option<Job>,
    call: Option<String>,
    context: Option<Identity>,
    collecting: bool,
    ready: Arc<Notify>,
    expected: ExpectedLaunch,
    capture: Capture,
}

impl Armed {
    fn new(job: Job, expected: ExpectedLaunch, attempt: Attempt) -> Self {
        Self {
            feature: job.feature().to_owned(),
            attempt,
            since: Instant::now(),
            job: Some(job),
            call: None,
            context: None,
            ready: Arc::default(),
            expected,
            capture: Capture::Waiting,
            collecting: false,
        }
    }

    fn invalidate(&mut self, reason: &'static str) {
        self.capture = match self.capture {
            Capture::Waiting | Capture::Ready(_) => Capture::Ready(Err(reason.into())),
            Capture::Collected | Capture::Invalidated(_) => Capture::Invalidated(reason),
        };
        self.ready.notify_one();
    }
}

impl Ledger {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn arm(&self, cell: &str, session: Session) -> Result<Launch, String> {
        let launch = session.current().ok_or("unbound verification")?.clone();
        self.arm_job(cell, Job::Case(session))?;
        Ok(launch)
    }

    pub(crate) fn arm_job(&self, cell: &str, job: Job) -> Result<(), String> {
        let mut state = self.lock();
        if state.armed.contains_key(cell) {
            return Err("a workload is already armed in this cell".into());
        }
        let (expected, attempt) = match &job {
            Job::Case(session) => (
                session.current().ok_or("unbound verification")?.into(),
                Attempt::Case(state.native.start(session.recipe())),
            ),
            Job::Build(build) => (
                ExpectedLaunch::from(&build.command),
                Attempt::Build {
                    key: build.launch_identity(),
                    prior_interruptions: state.build_interruptions,
                },
            ),
        };
        state.armed.insert(cell.into(), Armed::new(job, expected, attempt));
        Ok(())
    }

    /// A declared repeat is a property of one unclaimed case, never its prerequisite.
    /// It cannot resolve the effects of an earlier invocation.
    pub fn expects(&self, cell: &str, arguments: &str) -> bool {
        let state = self.lock();
        state.armed.get(cell).is_some_and(|run| {
            run.call.is_none()
                && matches!(run.capture, Capture::Waiting)
                && matches!(run.job, Some(Job::Case(_)))
                && run.expected.matches_request(arguments)
        })
    }

    /// Match at command admission, not at exit. A concurrent command with
    /// similar output cannot supply the armed observation, and a rewritten
    /// launch must not leave Advance waiting for a receipt that cannot exist.
    pub fn bind(
        &self,
        cell: &str,
        call: &str,
        command: &[String],
        cwd: &str,
        exact: bool,
        context: (&codex_protocol::protocol::AskForApproval, &str, &str, &str),
    ) {
        let mut state = self.lock();
        let Some(run) = state.armed.get_mut(cell) else {
            return;
        };
        if !run.expected.matches(command, cwd) {
            return;
        }
        if exact && run.call.is_none() && matches!(run.capture, Capture::Waiting) {
            let Some(context) = launch::digest(&context) else {
                run.invalidate(MISSING_LAUNCH_CONTEXT);
                return;
            };
            run.context = Some(context);
            run.call = Some(call.to_owned());
        } else {
            run.invalidate(AMBIGUOUS_INVOCATION);
        }
    }

    pub fn capture(
        &self,
        cell: &str,
        call: &str,
        start: Instant,
        observe: impl FnOnce() -> Result<Observation, String>,
    ) -> bool {
        let mut state = self.lock();
        let Some(run) = state.armed.get_mut(cell) else {
            return false;
        };
        if start < run.since || run.call.as_deref() != Some(call) {
            return false;
        }
        if matches!(run.capture, Capture::Waiting) {
            run.capture = Capture::Ready(observe().and_then(|o| {
                if o.call_id == call {
                    Ok(o)
                } else {
                    Err("wrong command owner".into())
                }
            }));
            run.ready.notify_one();
        } else {
            run.invalidate(REPEATED_TERMINAL);
        }
        true
    }

    pub(crate) fn claim<'a>(&'a self, cell: &'a str) -> Result<Transfer<'a>, String> {
        let mut state = self.lock();
        let run = state.armed.get_mut(cell).ok_or("no armed command")?;
        if run.collecting {
            return Err(COMMAND_ALREADY_OBSERVED.into());
        }
        if run.call.is_none() && matches!(run.capture, Capture::Waiting) {
            run.capture = Capture::Ready(Err("no matching admitted launch for armed workload".into()));
        }
        run.collecting = true;
        Ok(Transfer {
            owner: self,
            cell,
            ready: run.ready.clone(),
            prerequisite: matches!(run.attempt, Attempt::Build { .. }),
            settled: false,
        })
    }

    pub fn close_cell(&self, cell: &str) {
        let mut state = self.lock();
        state.interrupt(cell);
    }

    pub(crate) fn building(&self, cell: &str) -> bool {
        self.lock()
            .armed
            .get(cell)
            .is_some_and(|run| matches!(run.job, Some(Job::Build(_))))
    }

    pub(crate) fn abandon(&self, cell: &str) -> Result<Option<Session>, String> {
        let mut state = self.lock();
        if state.armed.get(cell).is_some_and(|run| run.collecting) {
            return Err(COMMAND_ALREADY_OBSERVED.into());
        }
        match state.interrupt(cell) {
            Some(Job::Case(session)) => Ok(Some(session)),
            Some(Job::Build(_)) => Ok(None),
            None => Err("no matching armed workload in this cell".into()),
        }
    }

    /// Its run is already settled as interrupted. Only the receipt is left to keep.
    pub(crate) fn finish_abandoned(&self, key: &str, session: Session) -> Value {
        let (result, _) = session.finish(Some("command collection did not settle".into()));
        Self::store(&mut self.lock(), key.into(), &result);
        result
    }

    pub(crate) fn finish_unlaunched(
        &self,
        key: &str,
        session: Session,
        error: String,
    ) -> Value {
        let recipe = session.recipe();
        let (result, settlement) = session.finish(Some(error));
        let mut state = self.lock();
        let run = state.native.start(recipe);
        state.native.finish(run, settlement, None);
        Self::store(&mut state, key.into(), &result);
        result
    }

    fn store(state: &mut Inner, key: String, result: &Value) {
        if let Some(feature) = result["feature"].as_str()
            && let Some(status) = result["status"].as_str().and_then(FeatureStatus::from_wire)
        {
            state
                .latest
                .insert(feature.to_owned(), Latest::Finished(status));
        }
        let files = result["files"].as_array().map_or(&[][..], Vec::as_slice);
        let outcomes = result["outcomes"].as_array().map_or(&[][..], Vec::as_slice);
        let cases = outcomes.iter().take(MAX_REVIEW_ITEMS).map(|row| {
            json!({"id":row["id"],"run":row["run"],"call_id":row["call_id"],
                "exit_code":row["exit_code"],"expected_exit":row["expected_exit"],
                "matched":row["matched"],"stdout_sha256":row["stdout_sha256"]})
        }).collect::<Vec<_>>();
        let mut entry = json!({"feature":result["feature"],"status":result["status"],
            "call_id":key,"executions":outcomes.len(),"cases":cases,
            "files":&files[..files.len().min(MAX_REVIEW_ITEMS)],"file_count":files.len(),
            "gaps":result["gaps"].as_array().map(Vec::len),"basis":result["basis"]});
        if let Some(id) = result.get("obligation_id") {
            entry["obligation_id"] = id.clone();
        }
        let mut witnesses = outcomes.iter().filter_map(|row| {
            let witness = row.get("witness")?;
            Some((row, witness))
        });
        let shown = witnesses.by_ref().take(MAX_REVIEW_ITEMS).map(|(row, witness)| {
            json!({"id":row["id"],"run":row["run"],"call_id":row["call_id"],
                "exit_code":row["exit_code"],"expected_exit":row["expected_exit"],
                "stdout_sha256":row["stdout_sha256"],"requirement":witness["requirement"],
                "trigger":witness["trigger"],"consumer":witness["consumer"],
                "consumer_observed":row["consumer_observed"] == true})
        }).collect::<Vec<_>>();
        if !shown.is_empty() {
            entry["witness_count"] = (shown.len() + witnesses.count()).into();
            entry["witnesses"] = Value::Array(shown);
        }
        state.finished.insert(key, entry);
    }

    /// Take the expected exit and comparable case identity from the same armed call.
    pub fn expected_case(&self, cell: &str, call: &str) -> Option<ExpectedCase> {
        let state = self.lock();
        let armed = state.armed.get(cell).filter(|run| {
            run.call.as_deref() == Some(call) && matches!(run.capture, Capture::Waiting)
        })?;
        let (Job::Case(session), Attempt::Case(run)) = (armed.job.as_ref()?, &armed.attempt) else {
            return None;
        };
        // Case order and round number are not launch inputs. Changing the
        // binary permits comparison; changing other pins or policy does not.
        let launch = session.current()?;
        let case = *run.recipe.cases.get(session.current_case_id()?)?;
        let pinned = launch::digest(&(case, session.pins.get(1..)?, armed.context?))?;
        Some(ExpectedCase { exit: launch.exit_code, pinned, case })
    }

    pub fn completion_gap(&self, inspect_call: impl Fn(&str) -> Value) -> Option<String> {
        let state = self.lock();
        let pending = state.armed.values().map(|run| {
            (
                run.feature.as_str(),
                run.call.as_deref(),
                match &run.attempt {
                    Attempt::Case(run) => run.last_observed_call_id.as_deref(),
                    Attempt::Build { .. } => None,
                },
                Unfinished::Pending,
            )
        });
        let interrupted = state.interrupted_builds.iter().map(|build| (
            build.feature.as_str(),
            build.original_call_id.as_deref(),
            None,
            Unfinished::Settled(IncompleteKind::Interrupted),
        ));
        let incomplete = state.native.incomplete().map(|run| {
            (
                run.feature.as_str(),
                run.original_call_id.as_deref(),
                run.last_observed_call_id.as_deref(),
                Unfinished::Settled(run.kind),
            )
        });
        let open = pending.chain(interrupted).chain(incomplete).collect::<Vec<_>>();
        let open_labels = open.iter().map(|(feature, ..)| *feature).collect::<BTreeSet<_>>();
        let interrupted = listed(open_labels.into_iter().map(short))
            .map(|features| format!("{NATIVE_INTERRUPTION} {features}."));
        let failed = listed(
            state
                .native
                .failures()
                .map(|case| format!("{} / {}", short(&case.feature), short(&case.failure.id))),
        )
        .map(|cases| format!("{UNRECHECKED_NATIVE_CASES} {cases}."));
        let recipe_gaps = listed(state.native.recipe_gaps().map(|gap| short(&gap.feature)))
            .map(|recipes| format!("{UNRECHECKED_NATIVE_RECIPES} {recipes}."));
        let gaps = [interrupted, failed, recipe_gaps].into_iter().flatten().collect::<Vec<_>>();
        if gaps.is_empty() {
            return None;
        }
        let lookup = |call| inspect_call(call);
        let unfinished_calls = open.into_iter().map(|(feature, call, last, status)| {
            let mut entry = json!({"feature":short(feature),"status":status.as_str(),"original_command":call.map(&lookup)});
            if let Some(last) = last {
                entry["last_observed_command"] = lookup(last);
            }
            entry
        }).collect::<Vec<_>>();
        let failed_case_calls = state.native.failures().map(|case| {
            json!({"feature":short(&case.feature),"case_id":case.failure.id,
                "original_command":lookup(&case.failure.call_id)})
        }).collect::<Vec<_>>();
        let coverage_gap_calls = state.native.recipe_gaps().filter_map(|gap| {
            let call = gap.original_call_id.as_deref()?;
            Some(json!({"feature":short(&gap.feature),"last_observed_command":lookup(call)}))
        }).collect::<Vec<_>>();
        let summary = gaps.join(" ");
        let locators = json!({
            "unfinished_calls": unfinished_calls,
            "failed_case_calls": failed_case_calls,
            "coverage_gap_calls": coverage_gap_calls,
        });
        Some(format!("{summary} {NATIVE_GAP_RECOVERY}\n{locators}"))
    }

    /// Features whose newest finished attempt was not verified.
    pub fn unverified(&self) -> Option<String> {
        let state = self.lock();
        let open = state
            .latest
            .iter()
            .filter(|(_, latest)| latest.unverified());
        listed(open.map(|(feature, latest)| format!("{} ({})", short(feature), latest.as_str())))
    }

    pub fn summary(&self) -> Value {
        let state = self.lock();
        // Labels are a display projection. Multiple recipes and build occurrences
        // can still be open under a label whose latest observation was successful.
        let builds = &state.interrupted_builds;
        let mut interrupted_features = builds.iter()
            .map(|build| build.feature.as_str())
            .collect::<BTreeSet<_>>();
        let mut interrupted_recipes = 0usize;
        for run in state.native.incomplete().filter(|run| run.kind == IncompleteKind::Interrupted) {
            interrupted_recipes += 1;
            interrupted_features.insert(run.feature.as_str());
        }
        let latest = state
            .latest
            .iter()
            .map(|(feature, latest)| (feature, latest.as_str()))
            .collect::<BTreeMap<_, _>>();
        let unresolved = state
            .latest
            .iter()
            .filter(|(_, status)| status.unverified())
            .map(|(feature, _)| feature.as_str())
            .chain(state.native.failures().map(|case| case.feature.as_str()))
            .chain(state.native.recipe_gaps().map(|gap| gap.feature.as_str()))
            .chain(state.native.incomplete().map(|run| run.feature.as_str()))
            .chain(state.interrupted_builds.iter().map(|build| build.feature.as_str()))
            .collect::<BTreeSet<_>>()
            .len();
        json!({"observations":state.finished.values().collect::<Vec<_>>(),"latest":latest,
            "pending":state.armed.len(),
            "interrupted":builds.len() + interrupted_recipes,
            "interrupted_builds":builds.len(),"interrupted_recipes":interrupted_recipes,
            "interrupted_features":interrupted_features.len(),
            "unresolved":unresolved,"basis":"bound workloads only; not a verdict on other work"})
    }
}

// Claim a single observation before waiting. A cancelled or concurrently
// closed cell cannot transfer its evidence to a second workload in this cell.
pub(crate) struct Transfer<'a> {
    owner: &'a Ledger,
    cell: &'a str,
    ready: Arc<Notify>,
    prerequisite: bool,
    settled: bool,
}
impl Transfer<'_> {
    pub(crate) async fn collect(
        &self,
        token: &tokio_util::sync::CancellationToken,
    ) -> Result<(Job, Result<Observation, String>), String> {
        loop {
            let notified = self.ready.notified();
            {
                let mut state = self.owner.lock();
                let armed = state
                    .armed
                    .get_mut(self.cell)
                    .filter(|v| Arc::ptr_eq(&v.ready, &self.ready))
                    .ok_or("workload observation owner closed")?;
                if let Some(capture) = armed.capture.take_ready() {
                    return Ok((
                        armed.job.take().ok_or("missing verification session")?,
                        capture,
                    ));
                }
            }
            tokio::select! {
                _=notified=>{},
                _=token.cancelled()=>return Err("cancelled while waiting for terminal evidence".into()),
            }
        }
    }

    pub(crate) fn finish(
        mut self,
        key: &str,
        session: Session,
        error: Option<String>,
    ) -> Result<Value, String> {
        let failed = error.is_none().then(|| session.last_failed_case()).flatten();
        let unlaunched = self.prerequisite.then(|| session.recipe());
        let (mut result, settlement) = session.finish(error);
        if let WorkloadSettlement::Verified(binding) = &settlement {
            result["verified_sources"] = binding
                .as_ref()
                .map_or_else(|| json!({}), |b| json!(b.sources));
            result["verified_removed"] = binding
                .as_ref()
                .map_or_else(|| json!([]), |b| json!(b.removed));
            result["observed_sources"] = binding
                .as_ref()
                .map_or_else(|| json!([]), |b| json!(b.observed));
        }
        let mut state = self.owner.lock();
        self.check_transfer(&state)?;
        if let Some(armed) = state.armed.remove(self.cell) {
            if let Attempt::Case(run) = armed.attempt {
                if let Some(failure) = failed {
                    state.native.fail(&run, failure);
                }
                state.native.finish(run, settlement, armed.call.as_deref());
            } else if let Some(recipe) = unlaunched {
                let run = state.native.start(recipe);
                // The prerequisite's call is not a workload observation.
                state.native.finish(run, settlement, None);
            }
        }
        Ledger::store(&mut state, key.into(), &result);
        self.settled = true;
        Ok(result)
    }

    fn check_owner<'a>(&self, state: &'a Inner) -> Result<&'a Armed, String> {
        state
            .armed
            .get(self.cell)
            .filter(|v| Arc::ptr_eq(&v.ready, &self.ready))
            .ok_or_else(|| CLOSED_SESSION.into())
    }

    fn check_transfer(&self, state: &Inner) -> Result<(), String> {
        // Collection hands the receipt to async validation. Keep the original
        // invocation fenced until the caller commits a result or the next arm.
        match &self.check_owner(state)?.capture {
            Capture::Collected => Ok(()),
            Capture::Invalidated(reason) => Err((*reason).into()),
            Capture::Waiting | Capture::Ready(_) => Err("verification observation not collected".into()),
        }
    }

    pub(crate) fn next(mut self, session: Session) -> Result<Launch, String> {
        let mut state = self.owner.lock();
        self.check_transfer(&state)?;
        let launch = session.current().ok_or("unbound verification")?.clone();
        let armed = state.armed.remove(self.cell).ok_or(CLOSED_SESSION)?;
        let native = match armed.attempt {
            Attempt::Case(mut run) => {
                if let Some(failure) = session.last_failed_case() {
                    state.native.fail(&run, failure);
                }
                run.last_observed_call_id = armed.call;
                run
            }
            Attempt::Build { key, prior_interruptions } => {
                // Begin consumed this build's zero-exit observation and rechecked pins.
                // A concurrent interruption or an unproven product is not reconciled.
                if matches!(
                    session.build_binding,
                    Some(BuildBinding::Linked | BuildBinding::PartiallyLinked { .. })
                ) {
                    state.interrupted_builds.retain(|gap| {
                        // A build interrupted before admission has no process context.
                        gap.sequence > prior_interruptions
                            || gap.key != key
                            || (gap.context.is_some() && gap.context != armed.context)
                    });
                }
                state.native.start(session.recipe())
            }
        };
        state.armed.insert(
            self.cell.into(),
            Armed::new(Job::Case(session), (&launch).into(), Attempt::Case(native)),
        );
        self.settled = true;
        Ok(launch)
    }
}
impl Drop for Transfer<'_> {
    fn drop(&mut self) {
        if !self.settled {
            let mut state = self.owner.lock();
            if self.check_owner(&state).is_ok() {
                state.interrupt(self.cell);
            }
        }
    }
}
