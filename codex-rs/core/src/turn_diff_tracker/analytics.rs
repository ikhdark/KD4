//! Capture accepted-line evidence from the owning tracker at terminal publication.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;

use codex_protocol::protocol::EventMsg;

use crate::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::context::SharedTurnDiffTracker;

#[derive(Default)]
enum Source {
    #[default]
    Unobserved,
    Tracker(SharedTurnDiffTracker),
    /// Re-entry with a different tracker does not establish one net turn diff.
    Split,
}

#[derive(Default)]
struct TurnDiffSource(Mutex<Source>);

pub(crate) fn note_tracker(turn: &TurnContext, tracker: &SharedTurnDiffTracker) {
    let source = turn.extension_data.get_or_init(TurnDiffSource::default);
    let mut source = source.0.lock().unwrap_or_else(PoisonError::into_inner);
    match &*source {
        Source::Unobserved => *source = Source::Tracker(Arc::clone(tracker)),
        Source::Tracker(previous) if !Arc::ptr_eq(previous, tracker) => *source = Source::Split,
        Source::Tracker(_) | Source::Split => {}
    }
}

pub(crate) fn record_before_terminal(session: &Session, turn: &TurnContext, terminal: &EventMsg) {
    let timing = match terminal {
        EventMsg::TurnComplete(event) => event.timing.as_deref(),
        EventMsg::TurnAborted(event) => event.timing.as_deref(),
        _ => return,
    };
    // Terminal delivery may proceed while an admitted tool is still settling
    // after cancellation or a persistence failure. A free tracker lock alone
    // does not show that the final native patch delta reached the tracker.
    if !timing.is_some_and(|timing| timing.tool_closure.has_complete_coverage()) {
        return;
    }
    let Some(source) = turn.extension_data.get::<TurnDiffSource>() else { return; };
    let tracker = match &*source.0.lock().unwrap_or_else(PoisonError::into_inner) {
        Source::Tracker(tracker) => Arc::clone(tracker),
        Source::Unobserved | Source::Split => return,
    };
    // A busy or partial tracker is not positive evidence. Do not delay the
    // terminal channel, infer a zero, or use an earlier UI snapshot instead.
    let Ok(tracker) = tracker.try_lock() else { return; };
    if !tracker.patch_tracking_complete() {
        return;
    }
    session.services.analytics_events_client.track_final_turn_diff(
        &session.thread_id().to_string(),
        &turn.sub_id,
        tracker.rendered_diffs.values().map(String::as_str),
    );
}
