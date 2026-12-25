//! Owns the developer message that marks an unfinished turn in history.

use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;

use crate::config::Config;
use crate::context::ContextualUserFragment;
use codex_protocol::protocol::TurnAbortReason;
use crate::session::turn_context::TurnContext;
use crate::tasks::Session;
use std::sync::Arc;
use tracing::warn;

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

impl Session {
    pub(super) async fn record_interruption_marker(
        self: &Arc<Self>,
        turn_context: &Arc<TurnContext>,
        unsaved_records: &mut Vec<String>,
        abort_reason: &Option<TurnAbortReason>,
    ) {
        let history_marker = if matches!(
            *abort_reason,
            Some(TurnAbortReason::Interrupted | TurnAbortReason::SessionShutdown)
        ) {
            let mode = InterruptedTurnHistoryMarker::from_config(turn_context.config.as_ref());
            if matches!(mode, InterruptedTurnHistoryMarker::Disabled) {
                None
            } else if *abort_reason == Some(TurnAbortReason::SessionShutdown) {
                let history = self.clone_history().await;
                let plan = self.services.plan_store.snapshot().await;
                let guidance = crate::context::TurnAborted::shutdown_guidance(
                    history.raw_items(),
                    plan.as_ref(),
                );
                turn_boundary_history_marker(mode, &guidance)
            } else {
                let history = self.clone_history().await;
                let plan = self.services.plan_store.snapshot().await;
                let mut pending = history.tool_history_state_ref().pending_operation_calls();
                pending.extend(self.services.unified_exec_manager.pending_launch_calls().await);
                let guidance = crate::context::TurnAborted::interrupted_guidance(
                    history.raw_items(),
                    plan.as_ref(),
                    matches!(mode, InterruptedTurnHistoryMarker::Developer),
                    &turn_context.sub_id, &pending,
                );
                turn_boundary_history_marker(mode, &guidance)
            }
        } else {
            None
        };
        if let Some(marker) = history_marker
            && let Err(err) = self
                .record_conversation_items_durable(turn_context, std::slice::from_ref(&marker))
                .await
        {
            warn!(target: "codex_core::tasks",
                turn_id = %turn_context.sub_id,
                "failed to persist interrupted-turn marker before terminal event: {err}"
            );
            unsaved_records.push(format!("interrupted-turn marker ({err})"));
        }
    }
}
