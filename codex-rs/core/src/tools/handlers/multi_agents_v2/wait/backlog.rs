//! Owns draining consecutive wake pages into one, falling back to the first when the rest cannot be proved safe.

use std::sync::Arc;

use codex_agent_task_store::LocalAgentTaskStore;
use codex_agent_task_store::WakeRead;

use crate::FunctionCallError;
use crate::agent::task_coordinator::AgentTaskCoordinator;
use crate::session::turn_context::TurnContext;

use super::WAIT_TRACE_TARGET;
use super::activity::WaitOutcome;
use super::authority::hydrate_assignments;
use super::cursor::ProgressScan;
use super::open_wait::EndedWait;
use super::open_wait::OpenWait;
use super::progress::Progress;
use super::result::wait_cancelled;
use super::wake_pages::BacklogPageRead;
use super::wake_pages::MISSING_CURSOR;
use super::wake_pages::WakeEventDrain;
use super::wake_pages::WakePageAcceptance;
use super::wake_pages::read_next_wake_page;
use super::wake_pages::wake_assignment_ids;

fn internally_drained_pages(drain: &WakeEventDrain) -> u32 {
    u32::try_from(drain.internally_drained_pages()).unwrap_or(u32::MAX)
}

fn cancel_drain(turn: &TurnContext, drain: &WakeEventDrain) -> EndedWait {
    turn.turn_timing_state
        .record_internally_drained_waits(internally_drained_pages(drain));
    wait_cancelled().into()
}

pub(super) async fn drain_backlog(
    open: &mut OpenWait<'_>,
    coordinator: &AgentTaskCoordinator,
    store: &Arc<LocalAgentTaskStore>,
    root_session_id: &str,
    scan: &mut ProgressScan,
    outcome: WaitOutcome,
    first_page: WakeRead,
) -> Result<Progress, EndedWait> {
    let cursor = scan.cursor;
    if open.cancellation_token.is_cancelled() {
        return Err(wait_cancelled().into());
    }
    let first_assignment_ids = wake_assignment_ids(&first_page);
    let first_hydration = open.before_delivery(hydrate_assignments(coordinator, &first_assignment_ids), cursor).await?
        .map_err(|error| {
            FunctionCallError::RespondToModel(format!(
                "agent_team/wait could not hydrate its first durable event page: {error}"
            ))
        })?;
    let mut drain = WakeEventDrain::new(scan.scan_cursor, first_page.clone(), first_hydration)
        .map_err(FunctionCallError::RespondToModel)?;
    let mut drain_outcome = outcome;
    let mut fail_open = false;

    while drain.should_continue() {
        let Some(next_cursor) = drain.cursor() else {
            fail_open = true;
            break;
        };
        let next_page = match read_next_wake_page(
            store,
            root_session_id,
            next_cursor,
            &mut open.input,
            open.cancellation_token,
            open.deadline,
        )
        .await
        {
            BacklogPageRead::Page(Ok(page)) => {
                open.checkpoint(cursor)?;
                page
            },
            BacklogPageRead::TimedOut => return Err(open.timed_out(cursor)),
            BacklogPageRead::Page(Err(error)) => {
                open.checkpoint(cursor)?;
                tracing::debug!(
                    target: WAIT_TRACE_TARGET,
                    %error,
                    cursor = %next_cursor,
                    "agent_team/wait backlog drain failed open after a durable page read error"
                );
                fail_open = true;
                break;
            }
            BacklogPageRead::Activity(activity) => {
                drain_outcome = activity;
                break;
            }
            BacklogPageRead::Cancelled => return Err(cancel_drain(open.turn, &drain)),
        };
        if open.cancellation_token.is_cancelled() {
            return Err(cancel_drain(open.turn, &drain));
        }
        if let Some(activity) = open.pending_input(cursor).await?
        {
            drain_outcome = activity;
            break;
        }

        let assignment_ids = wake_assignment_ids(&next_page);
        let hydration = match open.before_delivery(hydrate_assignments(coordinator, &assignment_ids), cursor).await? {
            Ok(hydration) => hydration,
            Err(error) => {
                tracing::debug!(
                    target: WAIT_TRACE_TARGET,
                    %error,
                    cursor = %next_cursor,
                    "agent_team/wait backlog drain failed open after assignment hydration failed"
                );
                fail_open = true;
                break;
            }
        };
        if open.cancellation_token.is_cancelled() {
            return Err(cancel_drain(open.turn, &drain));
        }
        if let Some(activity) = open.pending_input(cursor).await?
        {
            drain_outcome = activity;
            break;
        }
        match drain.push(next_page, hydration) {
            WakePageAcceptance::Accepted => {}
            WakePageAcceptance::AggregateBoundReached => break,
            WakePageAcceptance::FailOpen(message) => {
                tracing::debug!(
                    target: WAIT_TRACE_TARGET,
                    reason = message,
                    cursor = %next_cursor,
                    "agent_team/wait backlog drain could not prove a safe continuation"
                );
                fail_open = true;
                break;
            }
        }
    }

    if !fail_open && drain_outcome == WaitOutcome::DurableActivity {
        if open.cancellation_token.is_cancelled() {
            return Err(cancel_drain(open.turn, &drain));
        }
        if let Some(activity) = open.pending_input(cursor).await?
        {
            drain_outcome = activity;
        } else if drain.internally_drained_pages() > 0 {
            let assignment_ids = drain.assignment_ids();
            match open.before_delivery(hydrate_assignments(coordinator, &assignment_ids), cursor).await? {
                Ok(hydration) => {
                    if let Err(message) = drain.replace_if_same_revisions(hydration) {
                        tracing::debug!(
                            target: WAIT_TRACE_TARGET,
                            reason = message,
                            "agent_team/wait backlog drain failed open at its final task revision fence"
                        );
                        fail_open = true;
                    }
                }
                Err(error) => {
                    tracing::debug!(
                        target: WAIT_TRACE_TARGET,
                        %error,
                        "agent_team/wait backlog drain failed open at its final task hydration fence"
                    );
                    fail_open = true;
                }
            }
        }
    }

    if fail_open {
        let hydration = open.before_delivery(hydrate_assignments(coordinator, &first_assignment_ids), cursor).await?
            .map_err(|error| {
                FunctionCallError::RespondToModel(format!(
                    "agent_team/wait could not fail open to its first durable event page: {error}"
                ))
            })?;
        drain = WakeEventDrain::new(scan.scan_cursor, first_page, hydration)
            .map_err(FunctionCallError::RespondToModel)?;
    }

    drain.cursor().ok_or_else(|| {
        FunctionCallError::RespondToModel(MISSING_CURSOR.to_string())
    })?;
    scan.drained_event_pages = scan
        .drained_event_pages
        .saturating_add(internally_drained_pages(&drain));
    let (wake_read, hydrated_assignments) = drain.finish();
    Ok(Progress {
        outcome: drain_outcome,
        wake_read,
        hydrated_assignments,
        settled_revision: None,
    })
}
