//! Owns rolling a thread back by whole turns.

use std::sync::Arc;

use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;

use crate::session::session::Session;
use super::default_turn_or_report;
use crate::tasks::TASK_START_GATE_OPEN;

/// As long as the start of a turn waits for the one before it.
const CLOSING_TURN_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

pub async fn thread_rollback(
    sess: &Arc<Session>,
    sub_id: String,
    num_turns: Option<u32>,
    expected_turn_id: Option<&str>,
) {
    if num_turns == Some(0) {
        sess.send_event_raw(Event {
            id: sub_id,
            msg: EventMsg::Error(ErrorEvent {
                message: "num_turns must be >= 1".to_string(),
                replay_disposition: None,
                codex_error_info: Some(CodexErrorInfo::ThreadRollbackFailed),
            }),
        })
        .await;
        return;
    }

    // A stopped turn only has its last records to write. One that still works is refused below.
    let _ = sess.wait_for_turn_finalization(CLOSING_TURN_WAIT).await;
    // Automatic idle work can start outside the submission loop. Keep admission
    // through snapshot loading and transfer it to the cancellation-shielded commit.
    let Ok(task_start_permit) = Arc::clone(&sess.task_start_gate).acquire_owned().await else {
        unreachable!("{TASK_START_GATE_OPEN}");
    };
    let has_active_turn = { sess.active_turn.lock().await.is_some() };
    if has_active_turn {
        drop(task_start_permit);
        sess.send_event_raw(Event {
            id: sub_id,
            msg: EventMsg::Error(ErrorEvent {
                message: "Cannot rollback while a turn is in progress.".to_string(),
                replay_disposition: None,
                codex_error_info: Some(CodexErrorInfo::ThreadRollbackFailed),
            }),
        })
        .await;
        return;
    }

    let Some(turn_context) =
        default_turn_or_report(sess, sub_id, CodexErrorInfo::ThreadRollbackFailed).await
    else {
        return;
    };
    let committed = sess
        .commit_rollback_history(
            &turn_context,
            num_turns,
            expected_turn_id,
            task_start_permit,
        )
        .await;
    let rollback_event = match committed {
        Ok(event) => event,
        Err(err) => {
            sess.send_event_raw(Event {
                id: turn_context.sub_id.clone(),
                msg: EventMsg::Error(ErrorEvent {
                    message: format!(
                        "failed to commit rollback marker; no rollback success was published: {err}"
                    ),
                    replay_disposition: None,
                    codex_error_info: Some(CodexErrorInfo::ThreadRollbackFailed),
                }),
            })
            .await;
            return;
        }
    };
    sess.deliver_event_raw(Event {
        id: turn_context.sub_id.clone(),
        msg: EventMsg::ThreadRolledBack(rollback_event),
    })
    .await;
}
