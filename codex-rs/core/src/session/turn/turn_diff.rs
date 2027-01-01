//! Owns showing the turn's file diff to clients.

use std::path::PathBuf;
use std::sync::Arc;

use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TurnDiffEvent;
use codex_protocol::protocol::WarningEvent;
use tracing::instrument;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::context::SharedTurnDiffTracker;

/// Steering kind of a warning that the diff no longer covers every change.
const TURN_DIFF_NOTICE: &str = "turn_diff_notice";

#[instrument(target = "codex_core::session::turn", level = "trace", skip_all)]
pub(super) async fn turn_diff_display_root(
    sess: &Session,
    turn_context: &TurnContext,
) -> Option<PathBuf> {
    sess.services
        .git_workspace
        .snapshot(&turn_context.environments)
        .await
        .display_root()
        .or_else(|| turn_context.environments.cwd().map(codex_utils_absolute_path::AbsolutePathBuf::to_path_buf))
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
    send_turn_diff(sess, turn_context, unified_diff, invalidation_warning).await;
}

/// Both values come from one hold of the tracker lock, so each caller takes them itself.
pub(crate) async fn send_turn_diff(
    sess: &Session,
    turn_context: &TurnContext,
    unified_diff: Option<String>,
    invalidation_warning: Option<String>,
) {
    if let Some(message) = invalidation_warning {
        sess.send_event(turn_context, EventMsg::Warning(WarningEvent { message }))
            .await;
        sess.note_steering(turn_context, "warning", TURN_DIFF_NOTICE).await;
    }
    if let Some(unified_diff) = unified_diff {
        sess.send_event(turn_context, EventMsg::TurnDiff(TurnDiffEvent { unified_diff }))
            .await;
    }
}
