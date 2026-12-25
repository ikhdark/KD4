//! Owns the background task that batches queued entries into the log database.

use std::collections::VecDeque;
use std::sync::Arc;

use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::time::MissedTickBehavior;

use crate::LogEntry;
use crate::StateRuntime;
use crate::runtime::LogRetentionScope;
use crate::telemetry::LogRetentionEvent;
use super::LOG_BATCH_SIZE;
use super::LogSinkQueueConfig;

const TARGET_LOG_BATCH_BODY_BYTES: usize = 2 * 1024 * 1024;

// Flush replies share a claim on the error at their queue barrier, not on
// whatever error the inserter might record next.
type InsertErrorClaim = Arc<Mutex<Option<anyhow::Error>>>;

pub(super) enum LogDbCommand {
    Entry(Box<LogEntry>),
    Flush(oneshot::Sender<Option<InsertErrorClaim>>),
}

pub(super) async fn run_inserter(
    state_db: std::sync::Arc<StateRuntime>,
    mut receiver: mpsc::Receiver<LogDbCommand>,
    config: LogSinkQueueConfig,
) {
    let mut buffer = Vec::with_capacity(config.batch_size.min(LOG_BATCH_SIZE));
    let mut buffered_body_bytes = 0;
    let mut insert_error = None;
    let mut ticker = tokio::time::interval(config.flush_interval);
    // Flush once after a stall, then wait a full interval rather than replaying
    // elapsed ticks and reopening retention retries back-to-back.
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut pending_retention = Some(LogRetentionScope::for_reconciliation());
    let mut continuations = VecDeque::new();
    let mut maintenance = None;
    let mut resume_on_tick = false;
    // Consume the immediate startup tick so entries flush after the interval.
    ticker.tick().await;
    start_retention_maintenance(
        &state_db,
        &mut continuations,
        &mut pending_retention,
        &mut maintenance,
    );
    loop {
        tokio::select! {
            maybe_command = receiver.recv() => {
                match maybe_command {
                    Some(LogDbCommand::Entry(entry)) => {
                        buffered_body_bytes += entry.feedback_log_body.as_ref().map_or(0, String::len);
                        buffer.push(*entry);
                        if tracing::enabled!(target: "codex_state::log_batch_observation", tracing::Level::TRACE)
                            && let Some(thread_id) = buffer.last().and_then(|entry| entry.thread_id.as_deref())
                        {
                            tracing::trace!(
                                target: "codex_state::log_batch_observation",
                                thread_id,
                                pending_entries = buffer.len(),
                                batch_limit = config.batch_size,
                                "log_entry_buffered"
                            );
                        }
                        if buffer.len() >= config.batch_size
                            || buffered_body_bytes >= TARGET_LOG_BATCH_BODY_BYTES
                        {
                            buffered_body_bytes = 0;
                            flush(&state_db, &mut buffer, &mut insert_error, &mut pending_retention).await;
                        }
                    }
                    Some(LogDbCommand::Flush(reply)) => {
                        buffered_body_bytes = 0;
                        flush(&state_db, &mut buffer, &mut insert_error, &mut pending_retention).await;
                        let _ = reply.send(insert_error.clone());
                    }
                    None => {
                        flush(&state_db, &mut buffer, &mut insert_error, &mut pending_retention).await;
                        break;
                    }
                }
            }
            _ = ticker.tick() => {
                buffered_body_bytes = 0;
                resume_on_tick = false;
                flush(&state_db, &mut buffer, &mut insert_error, &mut pending_retention).await;
            }
            maintenance_result = async {
                if let Some(handle) = maintenance.as_mut() {
                    Some(handle.await)
                } else {
                    None
                }
            }, if maintenance.is_some() => {
                maintenance = None;
                let Some(maintenance_result) = maintenance_result else {
                    continue;
                };
                let unfinished = settle_retention_maintenance(&state_db, maintenance_result);
                resume_on_tick = unfinished.is_some();
                continuations.extend(unfinished);
            }
        }
        if !resume_on_tick {
            start_retention_maintenance(
                &state_db,
                &mut continuations,
                &mut pending_retention,
                &mut maintenance,
            );
        }
    }

    if let Some(handle) = maintenance.take() {
        continuations.extend(settle_retention_maintenance(&state_db, handle.await));
    }
    // Preserve the final cleanup opportunity after the queue closes. Keep
    // each quantum bounded and yield between quanta, even without the ticker.
    for mut scope in continuations.into_iter().chain(pending_retention) {
        loop {
            state_db.record_log_retention_event(LogRetentionEvent::Started);
            match state_db.prune_log_retention(&mut scope).await {
                Ok(true) => {
                    state_db.record_log_retention_event(LogRetentionEvent::Completed);
                    break;
                }
                Ok(false) => {
                    state_db.record_log_retention_event(LogRetentionEvent::ProgressPending);
                    tokio::task::yield_now().await;
                }
                Err(_err) => {
                    state_db.record_log_retention_event(LogRetentionEvent::Failed);
                    break;
                }
            }
        }
    }
}

type RetentionResult = (LogRetentionScope, anyhow::Result<bool>);

fn settle_retention_maintenance(
    state_db: &StateRuntime,
    result: Result<RetentionResult, tokio::task::JoinError>,
) -> Option<LogRetentionScope> {
    match result {
        Ok((_scope, Ok(true))) => {
            state_db.record_log_retention_event(LogRetentionEvent::Completed);
            None
        }
        Ok((scope, Ok(false))) => {
            state_db.record_log_retention_event(LogRetentionEvent::ProgressPending);
            Some(scope)
        }
        Ok((scope, Err(_err))) => {
            state_db.record_log_retention_event(LogRetentionEvent::Failed);
            state_db.record_log_retention_event(LogRetentionEvent::RetryPending);
            Some(scope)
        }
        Err(_join_err) => {
            state_db.record_log_retention_event(LogRetentionEvent::Failed);
            state_db.record_log_retention_event(LogRetentionEvent::RetryPending);
            Some(LogRetentionScope::for_reconciliation())
        }
    }
}

fn start_retention_maintenance(
    state_db: &std::sync::Arc<StateRuntime>,
    continuations: &mut VecDeque<LogRetentionScope>,
    pending: &mut Option<LogRetentionScope>,
    maintenance: &mut Option<tokio::task::JoinHandle<RetentionResult>>,
) {
    if maintenance.is_some() {
        return;
    }
    // Let new dirty keys make progress alongside a long-running reconciliation
    // without allowing an unbounded queue of parked work or resetting either cursor.
    if continuations.len() < 2
        && let Some(scope) = pending.take()
    {
        continuations.push_back(scope);
    }
    let Some(mut scope) = continuations.pop_front() else {
        return;
    };
    state_db.record_log_retention_event(LogRetentionEvent::Started);
    let state_db = std::sync::Arc::clone(state_db);
    *maintenance = Some(tokio::spawn(async move {
        let result = state_db.prune_log_retention(&mut scope).await;
        (scope, result)
    }));
}

pub(super) async fn flush(
    state_db: &StateRuntime,
    buffer: &mut Vec<LogEntry>,
    insert_error: &mut Option<InsertErrorClaim>,
    pending: &mut Option<LogRetentionScope>,
) {
    if buffer.is_empty() {
        return;
    }
    let result = state_db
        .insert_logs_deferred_retention(buffer.as_slice())
        .await;
    // Logging remains best-effort; replay after an ambiguous commit could
    // duplicate entries. Retain capacity and surface failure to explicit flush.
    buffer.clear();
    match result {
        Ok(scope) => {
            if let Some(pending) = pending.as_mut() {
                pending.merge(scope);
                state_db.record_log_retention_event(LogRetentionEvent::Coalesced);
            } else {
                *pending = Some(scope);
            }
        }
        Err(error) => {
            if let Some(claim) = insert_error.as_mut().and_then(Arc::get_mut) {
                // With no outstanding replies, coalesce failures as before,
                // or reuse the empty slot if its previous error was claimed.
                claim.get_mut().get_or_insert(error);
            } else {
                // An older reply cannot claim an error after its own barrier.
                // Keep that reply's slot intact and publish a new one.
                *insert_error = Some(Arc::new(Mutex::new(Some(error))));
            }
        }
    }
}
