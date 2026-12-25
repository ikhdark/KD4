//! Owns updating the turn diff after a patch.

use crate::session::turn::send_turn_diff;
use crate::tools::events::ToolEventCtx;
use crate::tools::events::patch::TurnDiffTrackerUpdate;

pub(super) async fn update_turn_diff(ctx: ToolEventCtx<'_>, tracker_update: TurnDiffTrackerUpdate<'_>) {
    if let Some(tracker) = ctx.turn_diff_tracker {
        let (unified_diff, invalidation_warning) = {
            let mut guard = tracker.lock().await;
            let unified_diff = match tracker_update {
                TurnDiffTrackerUpdate::Track {
                    environment_id,
                    delta,
                } => {
                    guard.track_delta_for_call(
                        environment_id.as_deref().unwrap_or_default(),
                        delta,
                        Some(ctx.call_id),
                        Some(&ctx.session.thread_id().to_string()),
                        ctx.workspace_bridges,
                    );
                    guard.take_unified_diff_if_changed()
                }
                TurnDiffTrackerUpdate::Invalidate => {
                    guard.record_invalidation_cause(serde_json::json!({
                        "call_id": ctx.call_id, "tool": "apply_patch",
                        "mutation_class": "unknown_patch_mutation",
                    }));
                    guard.record_unknown_mutation();
                    guard.take_unified_diff_if_changed()
                }
                TurnDiffTrackerUpdate::None => None,
            };
            (
                unified_diff,
                guard.take_invalidation_warning(),
            )
        };
        send_turn_diff(ctx.session, ctx.turn, unified_diff, invalidation_warning).await;
    }
}
