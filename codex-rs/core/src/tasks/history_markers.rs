//! Owns the developer message that marks an unfinished turn in history.

use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;

use crate::context::ContextualUserFragment;
use codex_protocol::protocol::TurnAbortReason;
use crate::session::turn_context::TurnContext;
use crate::tasks::Session;
use std::sync::Arc;
use tracing::warn;

/// Synthetic boundary for a snapshot copied mid-turn.
pub(crate) fn interrupted_turn_history_marker() -> ResponseItem {
    turn_boundary_history_marker(FORKED_MID_TURN)
}

const FORKED_MID_TURN: &str = "This fork copied a turn in progress. The boundary does not mean the source stopped or the user interrupted it. Reconcile uncertain effects with the owner before continuing; do not duplicate live work or reuse source process handles.";

/// Marker for a resumed rollout whose last turn recorded neither a completion
/// nor an interruption. Preserve the recorded evidence without inventing a
/// user interruption or claiming that no work occurred.
pub(crate) fn unfinished_turn_history_marker(without_result: &[&str]) -> ResponseItem {
    let guidance = crate::context::TurnAborted::unfinished_guidance(without_result);
    turn_boundary_history_marker(&guidance)
}

pub(crate) fn turn_boundary_history_marker(developer_guidance: &str) -> ResponseItem {
    ResponseItem::Message {
        id: None,
        role: "developer".to_string(),
        content: vec![ContentItem::InputText {
            text: crate::context::TurnAborted::new(developer_guidance).render(),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }
}

impl Session {
    /// What was open when the provider's reply was lost, and which request that was.
    pub(crate) async fn lost_reply_guidance(&self, turn: &TurnContext, goes_on: bool, request: &str) -> String {
        let history = self.clone_history().await;
        let plan = self.services.plan_store.snapshot().await;
        let mut pending = history.tool_history_state_ref().pending_operation_calls();
        pending.extend(self.services.unified_exec_manager.pending_launch_calls().await);
        let running = self.services.unified_exec_manager.running_handles().await;
        let guidance = crate::context::TurnAborted::reply_lost_guidance(
            goes_on, history.raw_items(), plan.as_ref(), &turn.sub_id, &pending, &running,
        );
        format!("{guidance}\n{request}")
    }

    pub(super) async fn record_interruption_marker(
        self: &Arc<Self>,
        turn_context: &Arc<TurnContext>,
        unsaved_records: &mut Vec<String>,
        abort_reason: &Option<TurnAbortReason>,
        stopped_agents: &[String],
    ) {
        let guidance = match abort_reason {
            None => match turn_context.provider_interruption_facts() {
                Some(facts) => Some(self.lost_reply_guidance(turn_context, /*goes_on*/ false, &facts).await),
                None => None,
            },
            Some(reason @ (TurnAbortReason::Interrupted | TurnAbortReason::SessionShutdown)) => {
                let history = self.clone_history().await;
                let plan = self.services.plan_store.snapshot().await;
                let mut pending = history.tool_history_state_ref().pending_operation_calls();
                pending.extend(self.services.unified_exec_manager.pending_launch_calls().await);
                Some(if *reason == TurnAbortReason::SessionShutdown {
                    crate::context::TurnAborted::shutdown_guidance(
                        history.raw_items(), plan.as_ref(), &turn_context.sub_id, &pending,
                    )
                } else {
                    let running = self.services.unified_exec_manager.running_handles().await;
                    crate::context::TurnAborted::interrupted_guidance(
                        history.raw_items(), plan.as_ref(), &turn_context.sub_id, &pending, &running,
                        &crate::session::turn_execution::bounded_path_list(stopped_agents),
                    )
                })
            }
            Some(_) => None,
        };
        let history_marker = guidance.map(|guidance| turn_boundary_history_marker(&guidance));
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
