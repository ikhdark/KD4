//! In-process binding of an armed case to the original command's terminal
//! observation. Neither submitted JSON, historical replay nor a shell exit
//! can manufacture it. A cell receives only its own original observation.
use crate::FeatureStatus;
use crate::workload::Launch;
use crate::workload::Observation;
use crate::workload::Session;
use serde_json::Value;
use serde_json::json;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::time::Instant;
use tokio::sync::Notify;

const COMMAND_ALREADY_OBSERVED: &str = "the original command already has an observer";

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
}

/// The newest attempt decides a feature. Earlier ones are history, not open work.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Latest {
    Interrupted,
    Finished(FeatureStatus),
}

impl Latest {
    fn as_str(self) -> &'static str {
        match self {
            Self::Interrupted => "interrupted",
            Self::Finished(status) => status.as_str(),
        }
    }

    fn unverified(self) -> bool {
        !matches!(
            self,
            Self::Interrupted | Self::Finished(FeatureStatus::Verified)
        )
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

struct Armed {
    feature: String,
    since: Instant,
    session: Option<Session>,
    call: Option<String>,
    collecting: bool,
    ready: Arc<Notify>,
    capture: Option<Result<Observation, String>>,
}

impl Armed {
    fn new(session: Session) -> Self {
        Self {
            feature: session.feature().to_owned(),
            since: Instant::now(),
            session: Some(session),
            call: None,
            ready: Arc::default(),
            capture: None,
            collecting: false,
        }
    }
}

impl Ledger {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn arm(&self, cell: &str, session: Session) -> Result<Launch, String> {
        let mut state = self.lock();
        let launch = session.current().ok_or("unbound verification")?.clone();
        if state.armed.contains_key(cell) {
            return Err("a workload is already armed in this cell".into());
        }
        state.armed.insert(cell.into(), Armed::new(session));
        Ok(launch)
    }

    /// Whether these are the arguments of the case this cell is about to launch.
    /// Its author declared it repeatable, so an earlier run that was cut off is
    /// no reason to refuse this one.
    pub fn expects(&self, cell: &str, arguments: &str) -> bool {
        let state = self.lock();
        let armed = state.armed.get(cell).filter(|run| run.call.is_none());
        let next = armed
            .and_then(|run| run.session.as_ref())
            .and_then(Session::current);
        next.zip(serde_json::from_str::<Value>(arguments).ok())
            .is_some_and(|(next, given)| {
                given == json!({"program":next.program,"args":next.args,"workdir":next.workdir})
            })
    }

    /// Match at command admission, not at exit. A concurrent command with
    /// similar output cannot supply the armed observation, and a rewritten
    /// launch must not leave Advance waiting for a receipt that cannot exist.
    pub fn bind(&self, cell: &str, call: &str, command: &[String], cwd: &str, exact: bool) {
        let mut state = self.lock();
        let Some(run) = state.armed.get_mut(cell) else {
            return;
        };
        let Some(next) = run.session.as_ref().and_then(Session::current) else {
            return;
        };
        use crate::workload::same_path as same;
        if !same(cwd, &next.workdir)
            || !command.first().is_some_and(|s| same(s, &next.program))
            || command[1..] != next.args
        {
            return;
        }
        if !exact || run.call.is_some() {
            run.capture = Some(Err("ambiguous or modified workload invocation".into()));
            run.ready.notify_one();
        } else {
            run.call = Some(call.to_owned());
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
        run.capture = Some(if run.capture.is_some() {
            Err("ambiguous repeated launch".into())
        } else {
            observe().and_then(|o| {
                if o.call_id == call {
                    Ok(o)
                } else {
                    Err("wrong command owner".into())
                }
            })
        });
        run.ready.notify_one();
        true
    }

    pub(crate) fn claim<'a>(&'a self, cell: &'a str) -> Result<Transfer<'a>, String> {
        let mut state = self.lock();
        let run = state.armed.get_mut(cell).ok_or("no armed command")?;
        if run.collecting {
            return Err(COMMAND_ALREADY_OBSERVED.into());
        }
        if run.call.is_none() && run.capture.is_none() {
            run.capture = Some(Err("no matching admitted launch for armed workload".into()));
        }
        run.collecting = true;
        Ok(Transfer {
            owner: self,
            cell,
            ready: run.ready.clone(),
            settled: false,
        })
    }

    pub fn close_cell(&self, cell: &str) {
        let mut state = self.lock();
        if let Some(armed) = state.armed.remove(cell) {
            state.latest.insert(armed.feature, Latest::Interrupted);
            armed.ready.notify_one();
        }
    }

    pub(crate) fn abandon(&self, cell: &str) -> Result<Session, String> {
        let mut state = self.lock();
        if state.armed.get(cell).is_some_and(|run| run.collecting) {
            return Err(COMMAND_ALREADY_OBSERVED.into());
        }
        state
            .armed
            .remove(cell)
            .and_then(|run| run.session)
            .ok_or_else(|| "no matching armed workload in this cell".into())
    }

    pub(crate) fn record(&self, key: String, result: &Value) {
        let mut state = self.lock();
        if let Some(feature) = result["feature"].as_str()
            && let Some(status) = result["status"].as_str().and_then(FeatureStatus::from_wire)
        {
            state
                .latest
                .insert(feature.to_owned(), Latest::Finished(status));
        }
        let entry = json!({"feature":result["feature"],"status":result["status"],
            "call_id":key,"executions":result["outcomes"].as_array().map(Vec::len),
            "gaps":result["gaps"].as_array().map(Vec::len),"basis":result["basis"]});
        state.finished.insert(key, entry);
    }

    pub fn completion_gap(&self) -> Option<String> {
        let state = self.lock();
        let pending = state.armed.values().map(|run| run.feature.as_str());
        let interrupted = state
            .latest
            .iter()
            .filter(|(_, latest)| **latest == Latest::Interrupted)
            .map(|(feature, _)| feature.as_str());
        let open = pending.chain(interrupted).collect::<BTreeSet<_>>();
        listed(open.into_iter().map(short))
            .map(|features| format!("Verification started but did not finish: {features}."))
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
        let count =
            |wanted: fn(Latest) -> bool| state.latest.values().filter(|v| wanted(**v)).count();
        let latest = state
            .latest
            .iter()
            .map(|(feature, latest)| (feature, latest.as_str()))
            .collect::<BTreeMap<_, _>>();
        json!({"observations":state.finished.values().collect::<Vec<_>>(),"latest":latest,
            "pending":state.armed.len(),"interrupted":count(|v| v == Latest::Interrupted),"unresolved":count(Latest::unverified),"basis":"bound workloads and ordered traces only; not a verdict on other work"})
    }
}

// Claim a single observation before waiting. A cancelled or concurrently
// closed cell cannot transfer its evidence to a second workload in this cell.
pub(crate) struct Transfer<'a> {
    owner: &'a Ledger,
    cell: &'a str,
    ready: Arc<Notify>,
    settled: bool,
}
impl Transfer<'_> {
    pub(crate) async fn collect(
        &self,
        token: &tokio_util::sync::CancellationToken,
    ) -> Result<(Session, Result<Observation, String>), String> {
        loop {
            let notified = self.ready.notified();
            {
                let mut state = self.owner.lock();
                let armed = state
                    .armed
                    .get_mut(self.cell)
                    .filter(|v| Arc::ptr_eq(&v.ready, &self.ready))
                    .ok_or("workload observation owner closed")?;
                if let Some(capture) = armed.capture.take() {
                    return Ok((
                        armed.session.take().ok_or("missing verification session")?,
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

    pub(crate) fn settle(mut self, next: Option<Session>) -> Result<Option<Launch>, String> {
        let mut state = self.owner.lock();
        let run = state
            .armed
            .get_mut(self.cell)
            .filter(|v| Arc::ptr_eq(&v.ready, &self.ready))
            .ok_or("closed verification session")?;
        let launch = if let Some(session) = next {
            let launch = session.current().ok_or("unbound verification")?.clone();
            *run = Armed::new(session);
            Some(launch)
        } else {
            state.armed.remove(self.cell);
            None
        };
        self.settled = true;
        Ok(launch)
    }
}
impl Drop for Transfer<'_> {
    fn drop(&mut self) {
        if !self.settled {
            self.owner.close_cell(self.cell);
        }
    }
}
