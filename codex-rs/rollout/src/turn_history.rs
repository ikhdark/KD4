//! Keeps the index of past turns level with the rollouts of a project, within a time limit.

mod extraction;
mod growth;

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use codex_state::StateRuntime;
use codex_state::TurnHistoryPass;
use codex_state::TurnHistoryScope;
use codex_state::TurnHistorySource;
use futures::StreamExt;
use tracing::warn;

use growth::Growth;

/// Reading is bound by the processor, and other sessions need it as well.
const MAX_CONCURRENT_READS: usize = 4;
/// A running thread appends before its row in the thread index follows. Look at the newest files themselves.
const ALWAYS_CHECKED: usize = 48;

/// How much of the project's history the index covers after a refresh.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TurnHistoryCoverage {
    /// Rollouts that exist and are in the index as they are now.
    pub current: usize,
    /// Rollouts that the time limit left for the next question. These are the oldest ones.
    pub pending: usize,
    /// Rollouts that could not be read or stored.
    pub failed: usize,
    /// Another question was still reading when the time ended, so nothing is known about the others.
    pub is_busy: bool,
}

/// Ends the reads when the caller goes away.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

enum Outcome {
    Current,
    Pending,
    Failed,
    /// Only the row of the thread is left. Holds the thread if the index does not know that yet.
    Gone(Option<TurnHistorySource>),
}

/// Reads what the project's rollouts gained since they were last read, the newest first. Rollouts only
/// grow, so a pass costs as much as the new part.
#[expect(
    clippy::await_holding_invalid_type,
    reason = "One reader at a time reads for all; the others give up at their deadline"
)]
pub async fn refresh_turn_history(
    db: &Arc<StateRuntime>, scope: &TurnHistoryScope, limit: Duration,
) -> anyhow::Result<TurnHistoryCoverage> {
    // Workers that ask at the same time would all read the same files. The first one reads for the others.
    static READER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let deadline = Instant::now() + limit;
    let Ok(_reader) = tokio::time::timeout_at(deadline.into(), READER.lock()).await else {
        return Ok(TurnHistoryCoverage { is_busy: true, ..Default::default() });
    };
    let sources = db.turn_history_sources(scope).await?;
    let stop = StopOnDrop(Arc::new(AtomicBool::new(false)));
    let mut coverage = TurnHistoryCoverage::default();
    let mut due = Vec::new();
    for (index, source) in sources.into_iter().enumerate() {
        if source.changed || index < ALWAYS_CHECKED {
            due.push(source);
        } else if source.frontier.as_ref().is_some_and(|frontier| frontier.seen_bytes > 0) {
            coverage.current += 1;
        }
    }
    let mut passes = futures::stream::iter(due)
        .map(|source| refresh(Arc::clone(db), source, deadline, Arc::clone(&stop.0)))
        .buffer_unordered(MAX_CONCURRENT_READS);
    let mut gone = Vec::new();
    while let Some(outcome) = passes.next().await {
        match outcome {
            Outcome::Current => coverage.current += 1,
            Outcome::Pending => coverage.pending += 1,
            Outcome::Failed => coverage.failed += 1,
            Outcome::Gone(source) => gone.extend(source),
        }
    }
    // Later refreshes need not look for them again.
    db.store_missing_rollouts(&gone).await?;
    Ok(coverage)
}

async fn refresh(db: Arc<StateRuntime>, source: TurnHistorySource, deadline: Instant, stop: Arc<AtomicBool>) -> Outcome {
    if Instant::now() >= deadline {
        return Outcome::Pending;
    }
    let read_from = source.clone();
    let is_over = move || stop.load(Ordering::Relaxed) || Instant::now() >= deadline;
    let read = tokio::task::spawn_blocking(move || growth::read(&read_from, &is_over)).await;
    let pass: TurnHistoryPass = match read {
        Ok(Ok(Growth::Grown(pass))) => pass,
        Ok(Ok(Growth::None)) => return Outcome::Current,
        Ok(Ok(Growth::Stopped)) => return Outcome::Pending,
        Ok(Ok(Growth::Missing)) => return Outcome::Gone(source.changed.then_some(source)),
        Ok(Err(error)) => {
            warn!(target: "codex_rollout::turn_history", thread_id = %source.thread_id, %error, "could not read a rollout for the turn index");
            return Outcome::Failed;
        }
        Err(error) => {
            warn!(target: "codex_rollout::turn_history", thread_id = %source.thread_id, %error, "a read for the turn index ended early");
            return Outcome::Failed;
        }
    };
    match db.store_turn_history(&source, &pass).await {
        // Otherwise another session stored the same growth first.
        Ok(_) => Outcome::Current,
        Err(error) => {
            warn!(target: "codex_rollout::turn_history", thread_id = %source.thread_id, %error, "could not store the turns of a rollout");
            Outcome::Failed
        }
    }
}
