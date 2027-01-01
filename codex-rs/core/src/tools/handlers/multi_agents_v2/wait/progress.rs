//! Owns what the user is told about a long wait of the root: for which workers, and since when.

use tokio::time::Instant;

use crate::session::turn_context::TurnContext;
use crate::session::turn_execution::bounded_path_list;

struct WorkerWait {
    workers: Vec<String>,
    since: Instant,
}

/// Names the workers of one wait until it is dropped.
pub(super) struct WaitProgress<'a> {
    turn: &'a TurnContext,
    since: Instant,
}

impl<'a> WaitProgress<'a> {
    pub(super) fn new(turn: &'a TurnContext) -> Self {
        Self { turn, since: Instant::now() }
    }

    pub(super) fn waits_for(&self, paths: impl Iterator<Item = String>) {
        let workers = paths.map(|path| path.rsplit('/').next().unwrap_or(&path).to_string()).collect();
        self.turn.extension_data.insert(WorkerWait { workers, since: self.since });
    }
}

impl Drop for WaitProgress<'_> {
    fn drop(&mut self) {
        self.turn.extension_data.remove::<WorkerWait>();
    }
}

/// The wait of this turn for its workers in words for the user, if it waits. `length` says how
/// long something lasts.
pub(crate) fn worker_wait(turn: &TurnContext, length: impl Fn(std::time::Duration) -> String) -> Option<String> {
    let wait = turn.extension_data.get::<WorkerWait>()?;
    Some(format!("Still working. Waiting for {} for {}.", bounded_path_list(&wait.workers), length(wait.since.elapsed())))
}
