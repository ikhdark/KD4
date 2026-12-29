//! Owns updating the turn diff after a patch.

use codex_apply_patch::AppliedPatchDelta;

use super::ToolEventCtx;
use crate::session::turn::send_turn_diff;
use crate::tools::handlers::workspace::Bridge;

pub(super) async fn update_turn_diff(
    ctx: ToolEventCtx<'_>,
    delta: &AppliedPatchDelta,
    workspace_bridges: &[Bridge],
) {
    if let Some(tracker) = ctx.turn_diff_tracker {
        let (unified_diff, invalidation_warning) = {
            let mut guard = tracker.lock().await;
            let unified_diff = if delta.has_no_effects() {
                None
            } else {
                crate::session::candidate::may_continue_work(ctx.turn);
                guard.track_delta_for_call(delta, Some(ctx.call_id), workspace_bridges);
                guard.take_unified_diff_if_changed()
            };
            (unified_diff, guard.take_invalidation_warning())
        };
        send_turn_diff(ctx.session, ctx.turn, unified_diff, invalidation_warning).await;
    }
}
