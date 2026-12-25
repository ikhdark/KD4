//! Owns settling a client's approval decision.

use std::sync::Arc;

use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ReviewDecision;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::WarningEvent;
use tracing::Instrument;
use tracing::warn;

use crate::session::PendingApproval;
use crate::session::session::Session;

/// Propagate a user's exec approval decision to the session.
/// Also optionally applies an execpolicy amendment.
pub(super) type ExecApprovalTail = Option<tokio::sync::oneshot::Receiver<()>>;

pub(super) async fn exec_approval(
    sess: &Arc<Session>,
    approval_id: String,
    turn_id: Option<String>,
    decision: ReviewDecision,
    tail: &mut ExecApprovalTail,
) {
    let Some((originating_turn_id, pending)) = sess
        .take_pending_approval(&approval_id, turn_id.as_deref(), |pending| {
            matches!(pending, PendingApproval::Command { .. })
        })
        .await
    else {
        warn!(target: super::LOG_TARGET, approval_id, "no live command approval matches the response");
        return;
    };
    let (approval, decision) = pending.admit_decision(&approval_id, decision);
    if matches!(decision, ReviewDecision::Abort) {
        let _ = sess.abort_turn_if_active(&originating_turn_id, TurnAbortReason::Interrupted).await;
        return;
    }
    let previous = tail.take().and_then(|mut previous| {
        matches!(previous.try_recv(), Err(tokio::sync::oneshot::error::TryRecvError::Empty))
            .then_some(previous)
    });
    if previous.is_none() && !matches!(decision, ReviewDecision::ApprovedExecpolicyAmendment { .. }) {
        let _ = approval.send(decision);
        return;
    }
    let event_turn_id = turn_id.unwrap_or(approval_id);
    let (completed, next) = tokio::sync::oneshot::channel();
    *tail = Some(next);
    // Only a claimed live approval can enqueue work. Keep approvals ordered,
    // but let Stop and other controls proceed while durable policy work runs.
    sess.terminal_tasks.spawn({
        let sess = Arc::clone(sess);
        async move {
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            settle_exec_approval(&sess, &event_turn_id, &decision).await;
            let _ = approval.send(decision);
            let _ = completed.send(());
        }
        .in_current_span()
    });
}

async fn settle_exec_approval(sess: &Arc<Session>, event_turn_id: &str, decision: &ReviewDecision) {
    if let ReviewDecision::ApprovedExecpolicyAmendment {
        proposed_execpolicy_amendment,
    } = decision
    {
        match sess
            .persist_execpolicy_amendment(proposed_execpolicy_amendment)
            .await
        {
            Ok(()) => {
                sess.record_execpolicy_amendment_message(
                    event_turn_id,
                    proposed_execpolicy_amendment,
                )
                .await;
            }
            Err(err) => {
                let message = format!("Failed to apply execpolicy amendment: {err}");
                tracing::warn!(target: super::LOG_TARGET, "{message}");
                let warning = EventMsg::Warning(WarningEvent { message });
                sess.send_event_raw(Event {
                    id: event_turn_id.to_owned(),
                    msg: warning,
                })
                .await;
            }
        }
    }
}

pub async fn patch_approval(sess: &Arc<Session>, id: String, decision: ReviewDecision) {
    let Some((originating_turn_id, PendingApproval::Patch(approval))) = sess
        .take_pending_approval(&id, None, |pending| matches!(pending, PendingApproval::Patch(_)))
        .await
    else {
        warn!(target: super::LOG_TARGET, id, "no live patch approval matches the response");
        return;
    };
    match decision {
        ReviewDecision::Abort => {
            let _ = sess.abort_turn_if_active(&originating_turn_id, TurnAbortReason::Interrupted).await;
        }
        ReviewDecision::ApprovedExecpolicyAmendment { .. }
        | ReviewDecision::NetworkPolicyAmendment { .. } => {
            warn!(target: super::LOG_TARGET, id, "policy amendments do not apply to patch approval");
            let _ = approval.send(ReviewDecision::Denied);
        }
        ReviewDecision::Approved | ReviewDecision::ApprovedForSession | ReviewDecision::Denied => {
            let _ = approval.send(decision);
        }
    }
}
