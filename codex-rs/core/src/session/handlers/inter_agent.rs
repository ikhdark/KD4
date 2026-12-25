//! Owns admitting a message from another agent.

use std::sync::Arc;

use codex_protocol::protocol::InterAgentCommunication;

use crate::session::session::Session;

/// Queues an inter-agent message, then lets the shared pending-work scheduler
/// decide whether an idle session should start a regular turn.
pub(super) async fn inter_agent_communication(
    sess: &Arc<Session>,
    sub_id: String,
    communication: InterAgentCommunication,
    admission: Option<super::super::MailboxAdmission>,
) {
    let trigger_turn = communication.trigger_turn;
    let (ack, validation_origin, task_message) = match admission {
        Some(admission) => (
            Some(admission.ack),
            admission.validation_origin,
            admission.task_message,
        ),
        None => (None, None, None),
    };
    let followup_wake = task_message.as_ref()
        .and_then(crate::agent::control::MailboxTaskMessage::followup_wake);
    let result = sess
        .input_queue
        .enqueue_mailbox_communication_with_origin(communication, validation_origin, task_message)
        .await;
    let accepted = matches!(&result, Ok(true));
    // Acknowledge queue admission before scheduling a turn, which can itself
    // communicate with other agents. Senders must not wait for turn startup.
    if let Some(ack) = ack {
        let _ = ack.send(result.map(|_| ()));
    }
    if !accepted {
        return;
    }
    crate::agent_communication::emit_agent_communication_receive(&sub_id);
    if trigger_turn && followup_wake.as_ref().is_none_or(|wake| wake.can_start()) {
        sess.maybe_start_turn_for_pending_work_with_sub_id(sub_id)
            .await;
    }
}
