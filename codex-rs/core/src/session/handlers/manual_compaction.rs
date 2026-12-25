//! Owns installing a compaction the user asked for.

use std::sync::Arc;

use codex_protocol::error::CodexErr;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TurnAbortReason;
use tracing::warn;

use crate::session::session::Session;
use crate::tasks::CompactTask;
use super::submission::cancel_preparation;

pub(super) async fn compact(
    sess: &Arc<Session>,
    sub_id: String,
    admission: &super::super::ManualCompactAdmission,
) {
    let result = if admission.is_cancelled() {
        Err(CodexErr::TurnAborted)
    } else {
        match sess.new_default_turn_with_sub_id(sub_id.clone()).await {
            Ok(turn_context) => sess
                .spawn_replacing_task(turn_context, Vec::new(), CompactTask, Some(admission))
                .await,
            Err(error) => {
                if !admission.is_cancelled() {
                    sess.send_event_raw_without_materializing_rollout(Event {
                        id: sub_id.clone(),
                        msg: EventMsg::Error(error.to_error_event(None)),
                    })
                    .await;
                }
                Err(error)
            }
        }
    };
    if let Err(error) = result {
        let reason = if admission.is_cancelled() {
            TurnAbortReason::Interrupted
        } else if sess.shutting_down.load(std::sync::atomic::Ordering::Acquire) {
            TurnAbortReason::SessionShutdown
        } else {
            warn!(target: super::LOG_TARGET, %error, turn_id = %sub_id, "manual compaction was not installed");
            TurnAbortReason::InternalError
        };
        let event = cancel_preparation(sess, sub_id, reason).await;
        sess.send_event_raw(event).await;
    }
}
