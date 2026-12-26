//! Stalled-assignment recovery and reservation-backed nudges during wait maintenance.

use super::AgentPath;
use super::AgentStatus;
use super::InterAgentCommunication;
use super::communication_from_plaintext_message;
use crate::agent::AgentControl;
use crate::agent::control::is_strict_descendant;
use crate::agent::status::is_final;
use crate::agent::task_coordinator::TerminalRecovery;
use crate::agent::task_coordinator::TypedFollowupAttempt;
use crate::agent_communication::AgentCommunicationContext;
use crate::agent_communication::AgentCommunicationKind;
use codex_agent_task_store::NonproductiveRecovery;
use std::sync::Arc;
use std::time::Duration;

const STALLED_NUDGE: &str = concat!(
    "Coordination nudge: no durable progress has been observed. ",
    "Continue each ready part of the assignment, including required verification. ",
    "If any part remains blocked, use agent_task/submit_receipt before your final report. ",
    "Name the exact blocker in blockers and include the affected criterion_results and available evidence. ",
    "Do not send progress messages or restart a stale validation loop.",
);

pub(super) async fn nudge_stalled_assignments(
    session: &Arc<crate::session::session::Session>,
    turn: &crate::session::turn_context::TurnContext,
    store: Option<&std::sync::Arc<codex_agent_task_store::LocalAgentTaskStore>>,
    root_session_id: Option<&str>,
    turn_state: Option<&tokio::sync::Mutex<crate::state::TurnState>>,
    nudged: &mut Vec<String>,
) -> bool {
    let (Some(store), Some(root_session_id)) = (store, root_session_id) else {
        return false;
    };
    let coordinator = session.services.agent_control.task_coordinator();
    if let Err(error) = coordinator.recover_unstarted_assignments().await {
        tracing::warn!(target: super::WAIT_TRACE_TARGET, %error, "failed to reconcile interrupted task launches");
    }
    let author = turn
        .session_source
        .get_agent_path()
        .unwrap_or_else(AgentPath::root);
    let Ok(bindings) = store
        .list_agent_task_bindings(root_session_id.to_string(), None)
        .await
    else {
        return false;
    };
    let now = chrono::Utc::now();
    let lease = chrono::Duration::seconds(codex_agent_task_store::DEFAULT_WORKSPACE_LEASE_SECONDS);
    let no_progress_before = now - lease;
    // Leave the second half of the lease for a response. At expiry
    // recovery already owns the attempt, so a nudge then is too late.
    let nudge_before = now - lease / 2;
    let mut fresh_nudge = false;
    for binding in bindings {
        if session
            .input_queue
            .pending_agent_activity(turn_state)
            .await
            .is_some()
        {
            break;
        }
        if !is_strict_descendant(&binding.agent_path, author.as_str()) {
            continue;
        }
        let Some(thread_id) = binding
            .thread_id
            .as_deref()
            .and_then(|value| codex_protocol::ThreadId::from_string(value).ok())
        else {
            continue;
        };
        let status = session.services.agent_control.get_status(thread_id).await;
        if !runtime_status_allows_nonproductive_recovery(&status) {
            // Status watches can see terminal before post-dispatch retains it.
            // The coordinator fences this fallback behind live/durable custody.
            let Ok(path) = AgentPath::try_from(binding.agent_path.as_str()) else {
                continue;
            };
            match coordinator
                .seal_missing_receipt_for_attempt(&path, thread_id, &status, binding.attempt_id)
                .await
            {
                Ok(TerminalRecovery::Sealed(assignment_id)) => {
                    coordinator.maybe_emit_terminal_metrics(assignment_id, &turn.session_telemetry).await;
                    continue;
                }
                Ok(TerminalRecovery::SettledOrPending) => continue,
                Ok(TerminalRecovery::Unattributed) => {}
                Err(error) => {
                    tracing::warn!(target: super::WAIT_TRACE_TARGET, %error, "terminal receipt recovery remains pending");
                    continue;
                }
            }
        }
        if session
            .input_queue
            .pending_agent_activity(turn_state)
            .await
            .is_some()
        {
            break;
        }
        match coordinator.recover_stalled_binding(&binding, no_progress_before).await {
            Ok(Some(NonproductiveRecovery::Recovered { productivity, receipt })) => {
                coordinator.maybe_emit_terminal_metrics(
                    receipt.assignment_id, &turn.session_telemetry,
                ).await;
                if coordinator.binding_for_assignment(receipt.assignment_id)
                    .is_some_and(|current| current.attempt_id == receipt.attempt_id)
                {
                    let _ = session.services.agent_control.interrupt_agent(thread_id).await;
                }
                if productivity.cancelled_expired_operation_count > 0 {
                    turn.session_telemetry.counter(
                        "codex.multi_agent.bounded_operation",
                        i64::from(productivity.cancelled_expired_operation_count),
                        &[("outcome", "cancelled_at_deadline")],
                    );
                }
                turn.session_telemetry.counter(
                    "codex.multi_agent.nonproductive_recovery",
                    1,
                    &[("outcome", "abandoned")],
                );
                continue;
            }
            Ok(Some(NonproductiveRecovery::Suspended(productivity))) => {
                turn.session_telemetry.counter(
                    "codex.multi_agent.bounded_operation",
                    i64::from(productivity.active_owned_operation_count),
                    &[("outcome", "suspended_recovery")],
                );
                continue;
            }
            Ok(Some(NonproductiveRecovery::NotEligible)) => {}
            // Stale binding or terminal custody: do not fall through to a nudge.
            Ok(None) => continue,
            Err(error) => {
                tracing::warn!(target: super::WAIT_TRACE_TARGET,
                    %error,
                    assignment_id = %binding.assignment_id,
                    "failed to evaluate nonproductive typed assignment"
                );
                continue;
            }
        }
        // Finish any accepted recovery/nudge before observing input, but do
        // not admit a new mutation after the passive wait has been steered.
        if session
            .input_queue
            .pending_agent_activity(turn_state)
            .await
            .is_some()
        {
            break;
        }
        let assignment_id = binding.assignment_id.to_string();
        let owner_session = Arc::clone(session);
        let owner_store = Arc::clone(store);
        let owner_author = author.clone();
        // The tracker, not the passive wait, owns a reservation from the first
        // SQLite write through mailbox acknowledgement or exact cleanup.
        match session.terminal_tasks.spawn(async move {
            deliver_stalled_nudge(owner_session, owner_store, binding, thread_id, owner_author, nudge_before).await
        }).await {
            Ok(true) => {
                fresh_nudge = true;
                if !nudged.contains(&assignment_id) {
                    nudged.push(assignment_id);
                }
            }
            Ok(false) => {}
            Err(error) => tracing::warn!(target: super::WAIT_TRACE_TARGET, %error, %assignment_id, "stalled-task nudge owner failed; admission is unconfirmed"),
        }
    }
    fresh_nudge
}

async fn deliver_stalled_nudge(
    session: Arc<crate::session::session::Session>,
    store: Arc<codex_agent_task_store::LocalAgentTaskStore>,
    binding: codex_agent_task_store::AgentTaskBinding,
    thread_id: codex_protocol::ThreadId,
    author: AgentPath,
    no_progress_before: chrono::DateTime<chrono::Utc>,
) -> bool {
    let control = &session.services.agent_control;
    let coordinator = control.task_coordinator();
    let Ok(receiver) = control.ensure_agent_known(thread_id) else {
        return false;
    };
    let Some(receiver_path) = receiver.agent_path.filter(|path| {
        path.as_str() == binding.agent_path && is_strict_descendant(path.as_str(), author.as_str())
    }) else {
        return false;
    };
    let reserved_at = chrono::Utc::now();
    let release = || async {
        for delay_ms in [0_u64, 100, 500, 2_000] {
            if delay_ms != 0 {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            }
            if let Err(error) = store.release_stalled_nudge_owned(
                binding.assignment_id, binding.attempt_id, reserved_at,
            ).await {
                tracing::warn!(target: super::WAIT_TRACE_TARGET, %error, assignment_id = %binding.assignment_id,
                    attempt_id = %binding.attempt_id, "failed to release an undelivered stalled-task nudge");
            } else {
                return;
            }
        }
    };
    match store.reserve_stalled_nudge_owned(
        binding.assignment_id, binding.attempt_id, no_progress_before, reserved_at,
    ).await {
        Ok(true) => {}
        Ok(false) => return false,
        Err(error) => {
            tracing::warn!(target: super::WAIT_TRACE_TARGET, %error, attempt_id = %binding.attempt_id, "stalled nudge reservation is unconfirmed");
            release().await;
            return false;
        }
    }
    match coordinator.stalled_nudge_binding_is_current(&binding, reserved_at).await {
        Ok(true) => {}
        result => {
            if let Err(error) = result {
                tracing::warn!(target: super::WAIT_TRACE_TARGET, %error, attempt_id = %binding.attempt_id, "failed to recheck stalled nudge binding");
            }
            release().await;
            return false;
        }
    }
    let communication = stalled_assignment_nudge(author, receiver_path);
    let context = AgentCommunicationContext::new(AgentCommunicationKind::Nudge, session.thread_id);
    let attempt = TypedFollowupAttempt {
        assignment_id: binding.assignment_id,
        attempt_id: binding.attempt_id,
    };
    match control.send_inter_agent_communication_for_attempt(
        thread_id, communication, context, Some(attempt),
    ).await {
        Ok(_) => true,
        Err(error) if AgentControl::send_error_precedes_delivery(&error) => {
            // Known refusal: nothing reached the receiver's mailbox.
            release().await;
            false
        }
        Err(error) => {
            // Lost acknowledgement or a storage error can follow a durable
            // write. Keep the reservation, but do not count this as delivered.
            tracing::warn!(target: super::WAIT_TRACE_TARGET, %error, attempt_id = %binding.attempt_id, "stalled nudge mailbox admission is unknown");
            false
        }
    }
}

fn stalled_assignment_nudge(author: AgentPath, recipient: AgentPath) -> InterAgentCommunication {
    communication_from_plaintext_message(
        author,
        recipient,
        STALLED_NUDGE.to_string(),
    )
}

fn runtime_status_allows_nonproductive_recovery(status: &AgentStatus) -> bool {
    matches!(status, AgentStatus::NotFound) || !is_final(status)
}
