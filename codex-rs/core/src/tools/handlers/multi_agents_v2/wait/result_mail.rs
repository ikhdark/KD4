//! Owns what messages mean for a wait: how long it expects the one with a finished child's result, which attempts they carry, and which of them is news.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;

use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AttemptId;
use codex_protocol::models::AgentMessageInputContent;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::AgentStatus;
use tokio::time::Instant;

use crate::agent::AgentControl;
use crate::agent::control::agent_parent;
use crate::agent_communication::completion::CarriedAttempt;
use crate::agent_communication::completion::carried_attempt;
use crate::session::session::Session;

use super::super::spawn::unstarted::says_not_started;
use super::open_wait::OpenWait;
use super::open_wait::earliest_deadline;
use super::open_wait::wait_until_deadline;

/// The message follows the child's receipt within its turn end, normally in a fraction of a
/// second. This only bounds a delivery that failed.
pub(super) const RESULT_MAIL_GRACE: Duration = Duration::from_secs(5);

/// Whether a result message of the caller's own child for this attempt is still to come: its turn
/// has ended, or it is `sealed` and about to end.
pub(super) async fn result_mail_pending(
    control: &AgentControl,
    caller: &str,
    assignment: AssignmentId,
    attempt: AttemptId,
    sealed: bool,
) -> bool {
    let coordinator = control.task_coordinator();
    let (Some(store), Ok(Some(binding))) =
        (coordinator.store(), coordinator.get_agent_task_binding(assignment).await)
    else {
        return false;
    };
    if binding.attempt_id != attempt || agent_parent(&binding.agent_path) != Some(caller) {
        return false;
    }
    // In the order in which a turn ends, so that no stage can pass unseen between two checks.
    if sealed
        && let Some(child) = binding.thread_id.as_deref().and_then(|id| codex_protocol::ThreadId::from_string(id).ok())
        && matches!(control.get_status(child).await, AgentStatus::PendingInit | AgentStatus::Running)
    {
        return true;
    }
    coordinator.live_terminal_dispatch_pending(attempt)
        || matches!(store.undelivered_terminal_outcome_agent_path(attempt).await, Ok(Some(_)))
}

/// The ended attempts whose complete result this agent already has as a message or gets with its
/// next request. Waits for messages that are still to come.
pub(super) async fn results_in_messages(
    open: &OpenWait<'_>,
    caller: &str,
    ended: &HashMap<AssignmentId, AttemptId>,
) -> HashSet<AttemptId> {
    let mut arrivals = open.input.receiver.clone();
    let until = earliest_deadline(open.deadline, Some(Instant::now() + RESULT_MAIL_GRACE));
    loop {
        arrivals.borrow_and_update();
        let carried = carried_attempts(open.session, ended.values()).await;
        let mut pending = false;
        for (assignment, attempt) in ended {
            pending = pending || !carried.contains_key(attempt)
                && result_mail_pending(&open.session.services.agent_control, caller, *assignment, *attempt, /*sealed*/ true).await;
        }
        if pending {
            tokio::select! {
                biased;
                _ = open.cancellation_token.cancelled() => {}
                _ = wait_until_deadline(until) => {}
                Ok(()) = arrivals.changed() => continue,
            }
        }
        return carried.into_iter()
            .filter_map(|(attempt, carried)| (carried == CarriedAttempt::Complete).then_some(attempt))
            .collect();
    }
}

/// Messages that already ended a wait, by ID. Unread ones would end every wait of the same cell.
#[derive(Default)]
struct NamedMail(Mutex<HashSet<String>>);

/// Ends when a message is here that carries none of the `returned` results: word of a queued worker
/// that was not started or, with `results`, that of a worker which ended before this wait looked.
pub(super) async fn news_by_mail(session: &Session, returned: &HashSet<AttemptId>, results: bool) {
    let named = session.services.session_extension_data.get_or_init(NamedMail::default);
    let (mut arrivals, _) = session.input_queue.subscribe_agent_activity(None).await;
    loop {
        arrivals.borrow_and_update();
        for mail in session.input_queue.pending_passive_mail().await {
            let Some(id) = mail.id.as_ref() else { continue };
            if (results || says_not_started(&mail.content))
                && returned.iter().all(|attempt| carried_attempt(&mail.content, *attempt).is_none())
                && named.0.lock().unwrap_or_else(PoisonError::into_inner).insert(id.to_string())
            {
                return;
            }
        }
        if arrivals.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// The attempts whose complete result this agent has read as a message.
pub(super) async fn results_in_history<'a>(
    session: &Session,
    attempts: impl Iterator<Item = &'a AttemptId> + Clone,
) -> HashSet<AttemptId> {
    let mut found = HashMap::new();
    look_in_history(session, attempts, &mut found).await;
    found.into_iter()
        .filter_map(|(attempt, carried)| (carried == CarriedAttempt::Complete).then_some(attempt))
        .collect()
}

async fn carried_attempts<'a>(
    session: &Session,
    attempts: impl Iterator<Item = &'a AttemptId> + Clone,
) -> HashMap<AttemptId, CarriedAttempt> {
    let mut found = HashMap::new();
    for mail in session.input_queue.pending_passive_mail().await {
        look(&mail.content, attempts.clone(), &mut found);
    }
    look_in_history(session, attempts, &mut found).await;
    found
}

fn look<'a>(
    message: &str,
    attempts: impl Iterator<Item = &'a AttemptId>,
    found: &mut HashMap<AttemptId, CarriedAttempt>,
) {
    for attempt in attempts {
        if let Some(carried) = carried_attempt(message, *attempt)
            && found.get(attempt) != Some(&CarriedAttempt::Complete)
        {
            found.insert(*attempt, carried);
        }
    }
}

async fn look_in_history<'a>(
    session: &Session,
    attempts: impl Iterator<Item = &'a AttemptId> + Clone,
    found: &mut HashMap<AttemptId, CarriedAttempt>,
) {
    for item in session.clone_history().await.raw_items() {
        if let ResponseItem::AgentMessage { content, .. } = item {
            for part in content {
                if let AgentMessageInputContent::InputText { text } = part {
                    look(text, attempts.clone(), found);
                }
            }
        }
    }
}