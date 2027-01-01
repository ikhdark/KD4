//! Workers that were asked for but have not started: what each waits for, and how that ends.

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;

use codex_agent_task_store::AssignmentId;
use codex_protocol::AgentPath;
use serde::Serialize;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::session::session::Session;

use super::staging::QueuedSpawn;
use super::write_order::Footprint;

const LAUNCH_ENDED_EARLY: &str = "its launch ended early";

#[derive(Clone, Debug)]
pub(crate) enum SpawnStage {
    Pending,
    Started(AssignmentId),
    /// Carries why.
    NotStarted(String),
}

impl SpawnStage {
    /// Waits for the final stage. A launch that vanished without one did not start a worker.
    pub(crate) async fn settled(mut stage: watch::Receiver<Self>) -> Self {
        stage.wait_for(|stage| !matches!(stage, Self::Pending)).await
            .map_or_else(|_| Self::NotStarted(LAUNCH_ENDED_EARLY.to_string()), |stage| stage.clone())
    }
}

struct Unstarted {
    /// Agent paths, for the cycle check and for what the root is shown.
    waits_for: Vec<String>,
    takes_over: Option<AssignmentId>,
    /// What the caller asked for, and what the worker may write.
    contract: String,
    footprint: Option<Arc<Footprint>>,
    /// The open plan row of a worker that the caller was told is queued. Cleared at the point
    /// of no return: from then on the worker belongs to its launch.
    queued: Option<String>,
    stage: watch::Sender<SpawnStage>,
    stop: CancellationToken,
}

#[derive(Debug, Serialize)]
pub(crate) struct QueuedWorker {
    pub(crate) task_name: String,
    /// Empty while only a free worker slot is missing.
    pub(crate) waiting_for: Vec<String>,
}

/// Lives with the root session and is never persisted: a queued worker ends with the turn that
/// asked for it.
#[derive(Default)]
pub(crate) struct UnstartedSpawns(Mutex<BTreeMap<String, Unstarted>>);

impl UnstartedSpawns {
    pub(crate) fn of(session: &Session) -> Arc<Self> {
        session.services.session_extension_data.get_or_init(Self::default)
    }

    fn entries(&self) -> MutexGuard<'_, BTreeMap<String, Unstarted>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `None` when a worker with this path is already about to start.
    pub(super) fn admit(self: &Arc<Self>, path: &AgentPath, contract: String) -> Option<SpawnTicket> {
        let path = path.to_string();
        let mut entries = self.entries();
        if entries.contains_key(&path) {
            return None;
        }
        let stop = CancellationToken::new();
        let stage = watch::Sender::new(SpawnStage::Pending);
        let ticket = SpawnTicket {
            spawns: Arc::clone(self),
            path: path.clone(),
            stop: stop.clone(),
            stage: stage.subscribe(),
            settled: false,
        };
        entries.insert(path, Unstarted { waits_for: Vec::new(), takes_over: None, contract, footprint: None, queued: None, stage, stop });
        Some(ticket)
    }

    pub(crate) fn stage_of(&self, path: &str) -> Option<watch::Receiver<SpawnStage>> {
        self.entries().get(path).map(|entry| entry.stage.subscribe())
    }

    /// The worker with this name, if it is queued with this very contract.
    pub(super) fn queued_as(&self, path: &str, contract: &str) -> Option<QueuedSpawn> {
        let entries = self.entries();
        let entry = entries.get(path).filter(|entry| entry.contract == contract)?;
        Some(QueuedSpawn {
            stage: entry.stage.subscribe(),
            task_name: path.to_string(),
            waiting_for: entry.waits_for.clone(),
            coverage_id: entry.queued.clone()?,
        })
    }

    /// Workers that were asked for earlier and write what `same` recognizes.
    pub(super) fn writers(&self, same: impl Fn(&Footprint) -> bool) -> Vec<String> {
        self.entries().iter()
            .filter(|(_, entry)| entry.footprint.as_deref().is_some_and(&same))
            .map(|(path, _)| path.clone())
            .collect()
    }

    /// The worker that is taking this assignment over right now. One that still waits for its own
    /// prerequisites has not touched it yet, and might even be waiting for the caller.
    pub(crate) fn successor_of(&self, assignment_id: AssignmentId) -> Option<watch::Receiver<SpawnStage>> {
        self.entries().values()
            .find(|entry| entry.takes_over == Some(assignment_id) && entry.waits_for.is_empty())
            .map(|entry| entry.stage.subscribe())
    }

    pub(crate) fn paths(&self) -> Vec<String> {
        self.entries().keys().cloned().collect()
    }

    pub(crate) fn queued(&self) -> Vec<QueuedWorker> {
        self.entries().iter().filter(|(_, entry)| entry.queued.is_some()).map(|(path, entry)| QueuedWorker {
            task_name: path.clone(),
            waiting_for: entry.waits_for.clone(),
        }).collect()
    }

    /// Whether this plan row belongs to a worker that has done nothing yet.
    pub(crate) fn holds_row(&self, coverage_id: &str) -> bool {
        self.entries().values().any(|entry| entry.queued.as_deref() == Some(coverage_id))
    }

    /// Withdraws a queued worker. Once it is starting, only its launch can end it.
    pub(crate) fn withdraw(&self, path: &str) -> bool {
        let entries = self.entries();
        let Some(entry) = entries.get(path).filter(|entry| entry.queued.is_some()) else { return false };
        entry.stop.cancel();
        true
    }

    /// The started workers on which the named ones depend, directly or through other unstarted
    /// workers. `None` when one of them can still start without any of these.
    pub(crate) fn held_up_by(&self, paths: &[String]) -> Option<Vec<String>> {
        let entries = self.entries();
        let mut pending = paths.to_vec();
        let mut seen = HashSet::new();
        let mut started = Vec::new();
        while let Some(path) = pending.pop() {
            if !seen.insert(path.clone()) {
                continue;
            }
            match entries.get(&path) {
                Some(entry) if entry.waits_for.is_empty() => return None,
                Some(entry) => pending.extend(entry.waits_for.iter().cloned()),
                None => started.push(path),
            }
        }
        Some(started)
    }
}

const NOT_STARTED: &str = "Queued worker ";

pub(super) fn not_started_mail(path: &str, reason: &str) -> String {
    format!("{NOT_STARTED}{path} was not started and did no work: {reason}.")
}

/// Whether this message says that nobody will do the work of a queued worker.
pub(crate) fn says_not_started(mail: &str) -> bool {
    mail.starts_with(NOT_STARTED)
}

/// The one owner of an unstarted worker. Dropping it reports that the worker did not start.
pub(super) struct SpawnTicket {
    spawns: Arc<UnstartedSpawns>,
    path: String,
    stop: CancellationToken,
    stage: watch::Receiver<SpawnStage>,
    settled: bool,
}

impl SpawnTicket {
    pub(super) fn path(&self) -> &str {
        &self.path
    }

    pub(super) fn stage(&self) -> watch::Receiver<SpawnStage> {
        self.stage.clone()
    }

    /// Cancelled when the root withdraws the worker.
    pub(super) fn withdrawn(&self) -> &CancellationToken {
        &self.stop
    }

    fn update(&self, change: impl FnOnce(&mut Unstarted)) {
        if let Some(entry) = self.spawns.entries().get_mut(&self.path) {
            change(entry);
        }
    }

    pub(super) fn takes_over(&self, assignment_id: Option<AssignmentId>) {
        self.update(|entry| entry.takes_over = assignment_id);
    }

    /// From now on later writers can be told to wait for this one.
    pub(super) fn writes(&self, footprint: Arc<Footprint>) {
        self.update(|entry| entry.footprint = Some(footprint));
    }

    /// Returns the cycle that this wait would close, if any.
    pub(super) fn wait_for(&self, paths: Vec<String>) -> Result<(), Vec<String>> {
        let mut entries = self.spawns.entries();
        if let Some(entry) = entries.get_mut(&self.path) {
            entry.waits_for = paths;
        }
        // Depth first from this worker. Only unstarted workers can close a cycle.
        let mut seen = HashSet::new();
        let mut trail = vec![(self.path.clone(), 0)];
        while let Some((path, next)) = trail.last_mut() {
            let following = entries.get(path.as_str()).and_then(|entry| entry.waits_for.get(*next)).cloned();
            *next += 1;
            match following {
                Some(path) if path == self.path => {
                    let mut cycle = trail.into_iter().map(|(path, _)| path).collect::<Vec<_>>();
                    cycle.push(path);
                    return Err(cycle);
                }
                Some(path) if seen.insert(path.clone()) => trail.push((path, 0)),
                Some(_) => {}
                None => { trail.pop(); }
            }
        }
        Ok(())
    }

    pub(super) fn mark_queued(&self, coverage_id: &str) {
        self.update(|entry| entry.queued = Some(coverage_id.to_string()));
    }

    /// The work it waits for is now done by another worker.
    pub(super) fn follow(&self, from: &str, to: &str) {
        self.update(|entry| {
            for path in entry.waits_for.iter_mut().filter(|path| *path == from) {
                *path = to.to_string();
            }
        });
    }

    /// Its prerequisites have ended. Only a slot can still be missing.
    pub(super) fn clear_prerequisites(&self) {
        self.update(|entry| entry.waits_for.clear());
    }

    /// The point of no return. False when the worker was withdrawn before it.
    pub(super) fn begin_launch(&self) -> bool {
        let mut entries = self.spawns.entries();
        if self.stop.is_cancelled() {
            return false;
        }
        if let Some(entry) = entries.get_mut(&self.path) {
            entry.queued = None;
        }
        true
    }

    pub(super) fn started(mut self, assignment_id: AssignmentId) {
        self.finish(SpawnStage::Started(assignment_id));
    }

    pub(super) fn not_started(mut self, reason: String) {
        self.finish(SpawnStage::NotStarted(reason));
    }

    fn finish(&mut self, stage: SpawnStage) {
        if std::mem::replace(&mut self.settled, true) {
            return;
        }
        // Remove first: whoever sees the final stage finds the worker where started ones are.
        let entry = self.spawns.entries().remove(&self.path);
        if let Some(entry) = entry {
            entry.stage.send_replace(stage);
        }
    }
}

impl Drop for SpawnTicket {
    fn drop(&mut self) {
        self.finish(SpawnStage::NotStarted(LAUNCH_ENDED_EARLY.to_string()));
    }
}
