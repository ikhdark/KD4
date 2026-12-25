//! Owns showing the turn's file diff to clients.

use std::path::PathBuf;
use std::sync::Arc;

use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TurnDiffEvent;
use tracing::instrument;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::context::SharedTurnDiffTracker;

#[instrument(target = "codex_core::session::turn", level = "trace", skip_all)]
pub(super) async fn turn_diff_display_roots(
    sess: &Session,
    turn_context: &TurnContext,
) -> Vec<(String, PathBuf)> {
    let mut roots = sess
        .services
        .git_workspace
        .snapshot(&turn_context.environments)
        .await
        .display_roots();
    if roots.is_empty()
        && let Some(cwd) = turn_context.environments.cwd()
    {
        roots.push((
            codex_exec_server::LOCAL_ENVIRONMENT_ID.to_owned(),
            cwd.to_path_buf(),
        ));
    }
    roots
}

pub(super) async fn publish_turn_diff(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    turn_diff_tracker: &SharedTurnDiffTracker,
) {
    let (unified_diff, invalidation_warning) = {
        let mut tracker = turn_diff_tracker.lock().await;
        (
            tracker.take_unified_diff_if_changed(),
            tracker.take_invalidation_warning(),
        )
    };
    if let Some(message) = invalidation_warning {
        sess.send_event(
            turn_context,
            EventMsg::Warning(codex_protocol::protocol::WarningEvent {
                message: message.to_string(),
            }),
        )
        .await;
        sess.note_steering(turn_context, "warning", "turn_diff_notice").await;
    }
    if let Some(unified_diff) = unified_diff {
        let msg = EventMsg::TurnDiff(TurnDiffEvent { unified_diff });
        sess.clone().send_event(turn_context, msg).await;
    }
}
