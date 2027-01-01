//! Owns the timing that a turn's terminal event carries, and that event's shape.

use std::sync::Arc;

use codex_protocol::ThreadId;
use codex_protocol::protocol::ErrorEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::SurfacedToolResult;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnAbortedEvent;
use codex_protocol::protocol::TurnCompleteEvent;
use codex_protocol::protocol::TurnTiming;

use crate::session::turn_context::TurnContext;
use crate::turn_timing::TurnTimingSnapshot;

/// `add_result` runs before the details are archived, so what it adds is retained too.
pub(super) async fn archive_terminal_timing(
    turn_context: &TurnContext,
    thread_id: ThreadId,
    snapshot: &TurnTimingSnapshot,
    add_result: impl FnOnce(&mut TurnTiming),
) -> TurnTiming {
    let mut timing = snapshot.protocol_timing();
    turn_context.turn_timing_state.retain_overflow_details(&mut timing).await;
    add_result(&mut timing);
    crate::turn_timing::attach_wall_clock_profile(&mut timing);
    crate::turn_timing::retain_turn_timing_details(
        timing,
        &turn_context.config.codex_home,
        &thread_id.to_string(),
    )
    .await
}

#[allow(clippy::large_enum_variant)]
pub(super) enum TurnEnding {
    Aborted(TurnAbortReason),
    Complete {
        last_agent_message: Option<String>,
        surfaced_result: Option<SurfacedToolResult>,
        error: Option<ErrorEvent>,
    },
}

pub(super) fn terminal_event(
    turn_context: &TurnContext,
    snapshot: &TurnTimingSnapshot,
    timing: Arc<TurnTiming>,
    ending: TurnEnding,
) -> EventMsg {
    match ending {
        TurnEnding::Aborted(reason) => EventMsg::TurnAborted(TurnAbortedEvent {
            turn_id: Some(turn_context.sub_id.clone()),
            reason,
            completed_at: snapshot.completed_at_unix_secs,
            duration_ms: snapshot.duration_ms,
            timing: Some(timing),
        }),
        TurnEnding::Complete { last_agent_message, surfaced_result, error } => {
            EventMsg::TurnComplete(TurnCompleteEvent {
                turn_id: turn_context.sub_id.clone(),
                last_agent_message,
                surfaced_result,
                error,
                completed_at: snapshot.completed_at_unix_secs,
                duration_ms: snapshot.duration_ms,
                time_to_first_token_ms: snapshot.time_to_first_token_ms,
                timing: Some(timing),
            })
        }
    }
}
