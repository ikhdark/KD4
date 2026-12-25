//! Owns the developer message that marks an unfinished turn in history.

use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;

use crate::config::Config;
use crate::context::ContextualUserFragment;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InterruptedTurnHistoryMarker {
    Disabled,
    Developer,
}

impl InterruptedTurnHistoryMarker {
    pub(crate) fn from_config(config: &Config) -> Self {
        if config.agent_interrupt_message_enabled {
            Self::Developer
        } else {
            Self::Disabled
        }
    }
}

/// Synthetic boundary for a snapshot copied mid-turn.
pub(crate) fn interrupted_turn_history_marker(
    marker: InterruptedTurnHistoryMarker,
) -> Option<ResponseItem> {
    turn_boundary_history_marker(
        marker,
        "This fork copied a turn in progress. The boundary does not mean the source stopped or the user interrupted it. Reconcile uncertain effects with the owner before continuing; do not duplicate live work or reuse source process handles.",
    )
}

/// Marker for a resumed rollout whose last turn recorded neither a completion
/// nor an interruption. Preserve the recorded evidence without inventing a
/// user interruption or claiming that no work occurred.
pub(crate) fn unfinished_turn_history_marker(
    marker: InterruptedTurnHistoryMarker,
    tool_calls: usize,
    tool_results: usize,
) -> Option<ResponseItem> {
    let guidance = crate::context::TurnAborted::unfinished_guidance(tool_calls, tool_results);
    turn_boundary_history_marker(marker, &guidance)
}

pub(super) fn turn_boundary_history_marker(
    marker: InterruptedTurnHistoryMarker,
    developer_guidance: &str,
) -> Option<ResponseItem> {
    match marker {
        InterruptedTurnHistoryMarker::Disabled => None,
        InterruptedTurnHistoryMarker::Developer => {
            let marker = crate::context::TurnAborted::new(developer_guidance);
            Some(ResponseItem::Message {
                id: None,
                role: "developer".to_string(),
                content: vec![ContentItem::InputText {
                    text: marker.render(),
                }],
                phase: None,
                internal_chat_message_metadata_passthrough: None,
            })
        }
    }
}
