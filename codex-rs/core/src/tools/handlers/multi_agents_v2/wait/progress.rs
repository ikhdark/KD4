//! Owns an ordinary wait: keep watching durable progress until some of it is worth returning.

use std::time::Duration;

use codex_agent_task_store::WakeRead;

use crate::FunctionCallError;

use super::super::spawn::unstarted::UnstartedSpawns;
use super::super::task_store_errors::task_store_context_error;
use super::activity::WaitOutcome;
use super::activity::read_wake_events;
use super::activity::wait_for_activity;
use super::authority::HydratedAssignments;
use super::backlog::drain_backlog;
use super::consumer::WaitConsumer;
use super::consumer::bound_attempt;
use super::cursor::ProgressScan;
use super::cursor::acquire_cursor;
use super::delivery::publish_delivery;
use super::dependencies::next_dependency_change;
use super::folds::fold_known_events;
use super::mailbox::wait_for_mailbox;
use super::maintenance::MaintenanceSchedule;
use super::open_wait::EndedWait;
use super::open_wait::OpenWait;
use super::owner_state::reportable_owners;
use super::report::report_progress;
use super::result::WaitAgentResult;
use super::result::record_delivered_wait;
use super::result::wait_cancelled;
use super::wake_pages::prove_durable_forward_progress;

/// What ended the watch, before it is shaped into a result.
pub(super) struct Progress {
    pub(super) outcome: WaitOutcome,
    pub(super) wake_read: WakeRead,
    pub(super) hydrated_assignments: HydratedAssignments,
    /// Set only when `hydrated_assignments` is the owner's complete settled state.
    pub(super) settled_revision: Option<i64>,
}

pub(super) async fn wait_for_progress(
    open: &mut OpenWait<'_>,
    maintenance_interval: Duration,
    explicit_timeout: bool,
) -> Result<WaitAgentResult, EndedWait> {
    let consumer = WaitConsumer::for_turn(open.session, open.turn);
    let cursor = acquire_cursor(open, &consumer).await?;
    let mut scan = ProgressScan::starting_at(cursor);
    let mut maintenance =
        MaintenanceSchedule::new(open.wait_started, maintenance_interval, explicit_timeout);
    let progress = next_progress(open, &consumer, &mut scan, &mut maintenance).await?;
    let mut result = report_progress(open, &consumer, &scan, &progress).await?;
    let committed = publish_delivery(open, &consumer, cursor, &mut result).await?;
    // The cursor and recovery pointer committed together. Do
    // not turn a committed result into a timeout or cancel it.
    if !committed {
        open.checkpoint(cursor)?;
    }
    if open.deadline.is_some() {
        record_delivered_wait(open.turn, progress.outcome, open.wait_started);
    }
    Ok(result)
}

async fn next_progress(
    open: &mut OpenWait<'_>,
    consumer: &WaitConsumer<'_>,
    scan: &mut ProgressScan,
    maintenance: &mut MaintenanceSchedule,
) -> Result<Progress, EndedWait> {
    let cursor = scan.cursor;
    let store = consumer.store.as_ref();
    let root_session_id = consumer.root_session_id.as_deref();
    loop {
        open.stop_for_input(cursor).await?;
        let current = open.before_delivery(read_wake_events(store, root_session_id, scan.scan_cursor), cursor).await?
            .map_err(|error| {
                task_store_context_error(
                    "wait_agent",
                    "agent_team/wait could not inspect durable progress before waiting",
                    error,
                )
            })?;
        let (mut outcome, mut wake_read) = if current.updated_agents.is_empty() {
            // A queued worker is pending work of this owner that has no assignment yet.
            if UnstartedSpawns::of(open.session).is_empty()
                && let Some((owners, revision)) = reportable_owners(open, consumer, cursor).await?
            {
                return Ok(Progress {
                    outcome: WaitOutcome::MaintenanceActivity,
                    wake_read: current,
                    hydrated_assignments: owners,
                    settled_revision: revision,
                });
            }
            let worker = open.turn.session_source.is_non_root_agent();
            // A worker without durable coordination has only input to wait
            // for. An empty stream on an initialized store can still grow.
            if worker && store.is_none() {
                return Err(wait_for_mailbox(open, cursor).await);
            }
            let caller = bound_attempt(open.session, open.turn);
            let wait = wait_for_activity(
                &mut open.input,
                open.deadline,
                maintenance.deadline(),
                store,
                root_session_id,
                scan.scan_cursor,
            );
            tokio::select! {
                biased;
                _ = open.cancellation_token.cancelled() => {
                    scan.record_drained_pages(open.turn);
                    return Err(wait_cancelled().into());
                }
                result = wait => {
                    open.checkpoint(cursor)?;
                    result
                },
                Some(mut result) = next_dependency_change(consumer, caller), if worker => {
                    // A single commit can wake both subscriptions. Prioritize
                    // the ordinary page even when its read is still in flight.
                    let page = open.before_delivery(
                        read_wake_events(store, root_session_id, scan.scan_cursor), cursor,
                    ).await?;
                    match page {
                        Ok(page) if page.updated_agents.is_empty() => {
                            scan.record_drained_pages(open.turn);
                            result.cursor = cursor.map(|id| id.to_string());
                            result.previous_delivery = open.previous_delivery.clone();
                            return Err(EndedWait::Returned(Box::new(result)));
                        }
                        page => page.map(|page| (WaitOutcome::DurableActivity, page)),
                    }
                }
            }
            .map_err(|error| {
                scan.record_drained_pages(open.turn);
                task_store_context_error(
                    "wait_agent",
                    "agent_team/wait could not read durable typed-task progress",
                    error,
                )
            })?
        } else {
            open.checkpoint(cursor)?;
            (WaitOutcome::DurableActivity, current)
        };

        if outcome == WaitOutcome::TimedOut {
            return Err(open.timed_out(cursor));
        }
        if outcome == WaitOutcome::BoundaryElapsed {
            let Some(maintained) = maintenance.run_if_due(open, consumer, scan).await? else {
                continue;
            };
            (outcome, wake_read) = maintained;
        }

        open.stop_for_input(cursor).await?;
        if matches!(outcome, WaitOutcome::Steered | WaitOutcome::MailboxActivity) {
            return Err(open.input_only(outcome, cursor));
        }
        if !wake_read.updated_agents.is_empty() {
            prove_durable_forward_progress(scan.scan_cursor, &wake_read).map_err(|message| {
                scan.record_drained_pages(open.turn);
                FunctionCallError::RespondToModel(message)
            })?;
        }

        let (false, Some(store), Some(root_session_id)) =
            (wake_read.updated_agents.is_empty(), store, root_session_id)
        else {
            return Ok(Progress {
                outcome,
                wake_read,
                hydrated_assignments: HydratedAssignments::default(),
                settled_revision: None,
            });
        };

        let mut drained =
            drain_backlog(open, consumer.coordinator, store, root_session_id, scan, outcome, wake_read).await?;
        if fold_known_events(open, consumer, store, scan, &mut drained).await? {
            continue;
        }
        return Ok(drained);
    }
}
