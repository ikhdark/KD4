//! Owns updating the turn diff after a patch.

use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TurnDiffEvent;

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
        if let Some(message) = invalidation_warning {
            ctx.session
                .send_event(
                    ctx.turn,
                    EventMsg::Warning(codex_protocol::protocol::WarningEvent {
                        message: message.to_string(),
                    }),
                )
                .await;
            ctx.session.note_steering(ctx.turn, "warning", "turn_diff_notice").await;
        }
        if let Some(unified_diff) = unified_diff {
            ctx.session
                .send_event(ctx.turn, EventMsg::TurnDiff(TurnDiffEvent { unified_diff }))
                .await;
        }
    }
}
