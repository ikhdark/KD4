//! Turn-boundary detection and fork-history reconstruction.
//!
//! These pure history transformations are shared by manager forks and resume
//! recovery; thread lifecycle and persistence stay in the parent module.

use crate::rollout::truncation;
use crate::tasks::interrupted_turn_history_marker;
use codex_app_server_protocol_projection::ThreadHistoryBuilder;
use codex_protocol::items::AgentMessageContent;
use codex_protocol::items::TurnItem;
use codex_protocol::models::MessagePhase;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::InitialHistory;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::TurnAbortReason;
use codex_protocol::protocol::TurnAbortedEvent;
use std::sync::Arc;

#[derive(Debug, Eq, PartialEq)]
enum SnapshotTurnState {
    Closed,
    Open {
        turn_id: Option<String>,
        start: Option<usize>,
    },
}

/// The turn a persisted rollout ends inside when the process stopped before
/// recording a completion or an interruption, with its ID (when explicit)
/// and the first rollout item belonging to that turn.
///
/// Unlike fork snapshots, a resumed rollout with only response items and no
/// lifecycle events is treated as finished: no evidence says the last request
/// was cut short.
pub(crate) fn resumed_rollout_unfinished_turn(
    rollout_items: &[RolloutItem],
) -> Option<(Option<String>, usize)> {
    match recorded_turn_state(rollout_items)? {
        SnapshotTurnState::Open { turn_id, start: Some(start) } => Some((turn_id, start)),
        SnapshotTurnState::Open { start: None, .. } | SnapshotTurnState::Closed => None,
    }
}

/// Share lifecycle and message evidence. Only a fork infers an open turn
/// from a synthetic response-only history when this evidence is absent.
fn recorded_turn_state(rollout_items: &[RolloutItem]) -> Option<SnapshotTurnState> {
    let mut builder = ThreadHistoryBuilder::new();
    for item in rollout_items {
        builder.handle_rollout_item(item);
    }
    if !builder.has_active_turn() {
        return None;
    }
    let start = builder.active_turn_start_index();
    let turn_id = builder.active_turn_id_if_explicit();
    let open = match &turn_id {
        Some(_) => !builder.active_turn_was_aborted(),
        None => implicit_turn_is_unfinished(rollout_items, start?)?,
    };
    Some(if open {
        SnapshotTurnState::Open { turn_id, start }
    } else {
        SnapshotTurnState::Closed
    })
}

fn snapshot_turn_state(history: &InitialHistory) -> SnapshotTurnState {
    let rollout_items = history.get_rollout_items();
    if let Some(state) = recorded_turn_state(rollout_items) {
        return state;
    }

    let Some(last_user_position) = truncation::user_message_positions_in_rollout(rollout_items)
        .last()
        .copied()
    else {
        return SnapshotTurnState::Closed;
    };

    // Synthetic fork/resume histories can contain user/assistant response items
    // without explicit turn lifecycle events. If the persisted snapshot has no
    // terminating boundary after its last user message, treat it as mid-turn.
    if rollout_items[last_user_position + 1..].iter().any(is_turn_boundary) {
        SnapshotTurnState::Closed
    } else {
        SnapshotTurnState::Open { turn_id: None, start: None }
    }
}

fn is_turn_boundary(item: &RolloutItem) -> bool {
    matches!(
        item,
        RolloutItem::EventMsg(EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_))
    )
}

fn implicit_turn_is_unfinished(
    rollout_items: &[RolloutItem],
    active_turn_start_index: usize,
) -> Option<bool> {
    // A model-only rollout doesn't prove that a request was interrupted.
    // Require its canonical user item, either at the opening boundary or
    // later in the turn with the same durable input ID.
    let has_user_input = match rollout_items.get(active_turn_start_index) {
        Some(RolloutItem::EventMsg(EventMsg::ItemCompleted(event))) => {
            matches!(&event.item, TurnItem::UserMessage(_))
        }
        Some(RolloutItem::ResponseItem(response))
            if crate::context_manager::is_user_turn_boundary(response) =>
        {
            response.id().is_some_and(|id| {
                rollout_items[active_turn_start_index + 1..].iter().any(|item| {
                    matches!(item, RolloutItem::EventMsg(EventMsg::ItemCompleted(event))
                        if matches!(&event.item, TurnItem::UserMessage(user) if user.id == id.as_str()))
                })
            })
        }
        _ => false,
    };
    if !has_user_input {
        return None;
    }

    // A model that names no phase ends its turn with an untagged answer.
    // Explicit progress is not turn completion.
    let completed = rollout_items[active_turn_start_index + 1..]
        .iter()
        .any(|item| {
            matches!(
                item,
                RolloutItem::EventMsg(EventMsg::ItemCompleted(event))
                    if matches!(&event.item, TurnItem::AgentMessage(message)
                        if message.interruption.is_none()
                            && matches!(message.phase, None | Some(MessagePhase::FinalAnswer))
                            && message.content.iter().any(|part| matches!(
                                part, AgentMessageContent::Text { text } if !text.is_empty()
                            )))
            ) || is_turn_boundary(item)
        });
    Some(!completed)
}

/// The history a fork starts from. A source that was mid-turn gets the same
/// `<turn_aborted>` marker that a real interrupt records.
pub(super) fn fork_history(history: InitialHistory) -> InitialHistory {
    let snapshot_state = snapshot_turn_state(&history);
    let history = match history {
        InitialHistory::Resumed(resumed) => {
            InitialHistory::Forked(Arc::unwrap_or_clone(resumed.history))
        }
        history => history,
    };
    match snapshot_state {
        SnapshotTurnState::Open { turn_id, .. } => append_interrupted_boundary(history, turn_id),
        SnapshotTurnState::Closed => history,
    }
}

/// Append the same persisted interrupt boundary used by the live interrupt path
/// to an existing fork snapshot after the source thread has been confirmed to
/// be mid-turn.
fn append_interrupted_boundary(
    history: InitialHistory,
    turn_id: Option<String>,
) -> InitialHistory {
    let aborted_event = RolloutItem::EventMsg(EventMsg::TurnAborted(TurnAbortedEvent {
        turn_id,
        reason: TurnAbortReason::Interrupted,
        completed_at: None,
        duration_ms: None,
        timing: None,
    }));

    let mut items = match history {
        InitialHistory::New | InitialHistory::Cleared => Vec::new(),
        InitialHistory::Forked(items) => items,
        InitialHistory::Resumed(resumed) => Arc::unwrap_or_clone(resumed.history),
    };
    items.push(RolloutItem::ResponseItem(interrupted_turn_history_marker()));
    items.push(aborted_event);
    InitialHistory::Forked(items)
}
