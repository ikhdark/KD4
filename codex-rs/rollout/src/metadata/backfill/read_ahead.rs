//! Owns bounded parallel reads that are handed back in watermark order.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use futures::FutureExt;
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use tracing::warn;

use super::BackfillPass;
use super::discovery::BackfillRolloutPath;
use super::memo::BackfillMemo;
use super::rollout_read::BackfillRead;
use super::rollout_read::finish_backfill_read;
use super::rollout_read::start_backfill_read;

/// Why no further read of a batch can be applied.
pub(super) enum ReadsEnded {
    Stopped,
    Exhausted,
}

/// One batch's reads. Dropping it drops the queued and in-flight attempts, but
/// a blocking scan already running ends only when the pass is abandoned.
pub(super) struct OrderedReads<'a> {
    pass: BackfillPass<'a>,
    memo_view: &'a BackfillMemo,
    parallelism: usize,
    unread: std::iter::Enumerate<std::slice::Iter<'a, BackfillRolloutPath>>,
    attempts: FuturesUnordered<BoxFuture<'a, (usize, BackfillRead)>>,
    ready: HashMap<usize, BackfillRead>,
    attempt_cancels: HashMap<usize, Arc<AtomicBool>>,
    deadline: Pin<Box<tokio::time::Sleep>>,
    soft_overrun: bool,
}

impl<'a> OrderedReads<'a> {
    pub(super) fn new(
        pass: BackfillPass<'a>,
        batch: &'a [BackfillRolloutPath],
        memo_view: &'a BackfillMemo,
        parallelism: usize,
    ) -> Self {
        Self {
            pass,
            memo_view,
            parallelism,
            unread: batch.iter().enumerate(),
            attempts: FuturesUnordered::new(),
            ready: HashMap::new(),
            attempt_cancels: HashMap::new(),
            deadline: Box::pin(tokio::time::sleep_until(pass.limit.stop_at)),
            soft_overrun: false,
        }
    }

    /// Return the read of rollout `index`, and whether it waited behind others.
    /// Call with each index of the batch in order.
    pub(super) async fn next_in_order(&mut self, index: usize) -> Result<(BackfillRead, bool), ReadsEnded> {
        let Self {
            pass,
            memo_view,
            parallelism,
            unread,
            attempts,
            ready,
            attempt_cancels,
            deadline,
            soft_overrun,
        } = self;
        let BackfillPass { runtime, limit, .. } = *pass;
        // Refill from out-of-order completions while the earliest read runs,
        // but cap the combined in-flight/completed window independently of
        // history size. Only the read stage owns concurrent futures.
        let read_ahead = *parallelism * 2;
        loop {
            while attempts.len() < *parallelism
                && attempts.len() + ready.len() < read_ahead
                && ((attempts.is_empty() && ready.is_empty()) || !limit.reached())
                && let Some((next_index, next)) = unread.next()
            {
                let start =
                    start_backfill_read(runtime, next, memo_view, limit.read_stop).await;
                if limit.read_stop.requested() {
                    return Err(ReadsEnded::Stopped);
                }
                let mut stop = limit.read_stop.clone();
                let cancel = Arc::new(AtomicBool::new(false));
                stop.speculative_cancel = Some(cancel.clone());
                attempt_cancels.insert(next_index, cancel);
                attempts.push(async move {
                    let attempt = finish_backfill_read(start, next, stop).await;
                    (next_index, attempt)
                }.boxed());
            }
            if let Some(attempt) = ready.remove(&index) {
                return Ok((attempt, true));
            }
            let completed = tokio::select! {
                biased;
                () = &mut *deadline, if !*soft_overrun => {
                    *soft_overrun = true;
                    for (&pending_index, cancel) in &*attempt_cancels {
                        if pending_index != index {
                            cancel.store(true, Ordering::Relaxed);
                        }
                    }
                    tracing::debug!(target: crate::metadata::LOG_TARGET,
                        "rollout backfill soft budget elapsed; settling only its ordered head"
                    );
                    continue;
                }
                completed = attempts.next() => completed,
            };
            // A cancelled scan did not observe the whole rollout: do not
            // count it as a failure or advance the watermark past it.
            if limit.read_stop.requested() {
                return Err(ReadsEnded::Stopped);
            }
            let Some((finished_index, attempt)) = completed else {
                warn!(target: crate::metadata::LOG_TARGET, "backfill read queue exhausted before its next ordered result");
                return Err(ReadsEnded::Exhausted);
            };
            attempt_cancels.remove(&finished_index);
            if finished_index == index {
                return Ok((attempt, false));
            }
            if !*soft_overrun {
                ready.insert(finished_index, attempt);
            }
        }
    }
}
