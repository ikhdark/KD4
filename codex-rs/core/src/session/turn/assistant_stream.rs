//! Owns the item a response is streaming, and what clients have seen of it.

use std::sync::Arc;

use codex_protocol::ResponseItemId;
use codex_protocol::error::CodexErr;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::AgentMessageContentDeltaEvent;
use codex_protocol::protocol::AgentReasoningSectionBreakEvent;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ReasoningContentDeltaEvent;
use codex_protocol::protocol::ReasoningRawContentDeltaEvent;

use crate::invariants::error_or_panic;
use crate::output_item_completion::TurnItemContributorPolicy;
use crate::output_item_completion::handle_non_tool_response_item;
use crate::output_item_completion::raw_assistant_output_text_from_item;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;

/// The item between its `added` and `done` events.
pub(super) struct StreamedItem {
    active_item: Option<TurnItem>,
    active_item_is_streaming_to_client: bool,
    defer_streamed_turn_items_for_contributors: bool,
}

impl StreamedItem {
    pub(super) fn new(sess: &Session) -> Self {
        // S1: only a contributor that may rewrite assistant text forces buffering. Contributors
        // that just annotate non-text fields keep true streaming, and buffered items still replay
        // their finalized text as a delta before completion.
        let defer_streamed_turn_items_for_contributors = sess
            .services
            .extensions
            .turn_item_contributors()
            .iter()
            .any(|contributor| contributor.mutates_assistant_text());
        Self {
            active_item: None,
            active_item_is_streaming_to_client: false,
            defer_streamed_turn_items_for_contributors,
        }
    }

    pub(super) async fn start(
        &mut self,
        sess: &Arc<Session>,
        turn_context: &Arc<TurnContext>,
        mut item: ResponseItem,
    ) {
        assign_missing_streamed_response_item_id(&mut item, /*active_item*/ None);
        if let Some(turn_item) = handle_non_tool_response_item(
            sess.as_ref(),
            TurnItemContributorPolicy::Skip,
            &item,
        )
        .await
        {
            let mut turn_item = turn_item;
            let stream_item_to_client = !self.defer_streamed_turn_items_for_contributors
                && crate::output_item_completion::deferred_final_output(
                    turn_context, &turn_item,
                ).is_none();
            if stream_item_to_client
                && let TurnItem::AgentMessage(agent_message) = &mut turn_item
                && let Some(text) = raw_assistant_output_text_from_item(&item)
            {
                agent_message.content =
                    vec![codex_protocol::items::AgentMessageContent::Text { text }];
            }
            if stream_item_to_client {
                sess.emit_turn_item_started(turn_context, &turn_item).await;
            }
            self.active_item = Some(turn_item);
            self.active_item_is_streaming_to_client = stream_item_to_client;
        }
    }

    /// Gives the finished item its streamed ID and returns the item clients already saw.
    pub(super) fn finish(&mut self, item: &mut ResponseItem) -> Option<TurnItem> {
        assign_missing_streamed_response_item_id(item, self.active_item.as_ref());
        let previously_active_item = self.active_item.take();
        let previously_streamed_item = if self.active_item_is_streaming_to_client {
            previously_active_item
        } else {
            None
        };
        self.active_item_is_streaming_to_client = false;
        previously_streamed_item
    }

    pub(super) async fn stream_text(
        &mut self,
        sess: &Arc<Session>,
        turn_context: &Arc<TurnContext>,
        delta: String,
    ) {
        if let Some(active) = self.active_item.as_mut() {
            if !self.active_item_is_streaming_to_client {
                return;
            }
            if let TurnItem::AgentMessage(message) = active {
                let item_id = message.id.as_str();
                if let Some(event) =
                    emit_streamed_assistant_text_delta(sess, turn_context, item_id, delta)
                .await
                {
                    apply_partial_agent_message_delta(active, &event);
                }
            } else {
                let event = AgentMessageContentDeltaEvent {
                    thread_id: sess.thread_id.to_string(),
                    turn_id: turn_context.sub_id.clone(),
                    item_id: active.id(),
                    delta,
                };
                sess.send_event(
                    turn_context,
                    EventMsg::AgentMessageContentDelta(event),
                )
                .await;
            }
        } else {
            error_or_panic("OutputTextDelta without active item".to_string());
        }
    }

    pub(super) async fn stream_reasoning_summary(
        &mut self,
        sess: &Session,
        turn_context: &TurnContext,
        delta: String,
        summary_index: i64,
    ) {
        if let Some(active) = self.active_item.as_mut() {
            if !self.active_item_is_streaming_to_client {
                return;
            }
            if let TurnItem::Reasoning(reasoning) = active {
                append_partial_reasoning_text(
                    &mut reasoning.summary_text,
                    summary_index,
                    &delta,
                );
            }
            let event = ReasoningContentDeltaEvent {
                thread_id: sess.thread_id.to_string(),
                turn_id: turn_context.sub_id.clone(),
                item_id: active.id(),
                delta,
                summary_index,
            };
            sess.send_event(turn_context, EventMsg::ReasoningContentDelta(event))
                .await;
        } else {
            error_or_panic("ReasoningSummaryDelta without active item".to_string());
        }
    }

    pub(super) async fn start_reasoning_summary_part(
        &mut self,
        sess: &Session,
        turn_context: &TurnContext,
        summary_index: i64,
    ) {
        if let Some(active) = self.active_item.as_mut() {
            if !self.active_item_is_streaming_to_client {
                return;
            }
            // Empty sections still occupy a slot in an interrupted snapshot.
            if let TurnItem::Reasoning(reasoning) = active {
                append_partial_reasoning_text(
                    &mut reasoning.summary_text,
                    summary_index,
                    "",
                );
            }
            let event =
                EventMsg::AgentReasoningSectionBreak(AgentReasoningSectionBreakEvent {
                    item_id: active.id(),
                    summary_index,
                });
            sess.send_event(turn_context, event).await;
        } else {
            error_or_panic("ReasoningSummaryPartAdded without active item".to_string());
        }
    }

    pub(super) async fn stream_raw_reasoning(
        &mut self,
        sess: &Session,
        turn_context: &TurnContext,
        delta: String,
        content_index: i64,
    ) {
        if let Some(active) = self.active_item.as_mut() {
            if !self.active_item_is_streaming_to_client {
                return;
            }
            if let TurnItem::Reasoning(reasoning) = active {
                append_partial_reasoning_text(
                    &mut reasoning.raw_content,
                    content_index,
                    &delta,
                );
            }
            let event = ReasoningRawContentDeltaEvent {
                thread_id: sess.thread_id.to_string(),
                turn_id: turn_context.sub_id.clone(),
                item_id: active.id(),
                delta,
                content_index,
            };
            sess.send_event(turn_context, EventMsg::ReasoningRawContentDelta(event))
                .await;
        } else {
            error_or_panic("ReasoningRawContentDelta without active item".to_string());
        }
    }

    pub(super) async fn close_unfinished(
        &mut self,
        sess: &Arc<Session>,
        turn_context: &Arc<TurnContext>,
        was_steered: bool,
        error: Option<&CodexErr>,
    ) {
        // Close only items that were actually streamed. These partial snapshots close
        // the item stream; the unchanged turn result still reports failure or interruption.
        if self.active_item_is_streaming_to_client
            && let Some(mut item) = self.active_item.take()
        {
            if let TurnItem::AgentMessage(message) = &mut item {
                message.phase = None;
                message.interruption = Some(if was_steered {
                    "Stream interrupted by new user input before provider item finalization".to_string()
                } else {
                    format!("Provider did not finalize this streamed prefix: {}",
                        error.map(ToString::to_string)
                            .unwrap_or_else(|| "response ended without output_item.done".to_string()))
                });
            }
            sess.emit_turn_item_completed(turn_context, item).await;
        }
    }
}

fn assign_missing_streamed_response_item_id(
    item: &mut ResponseItem,
    active_item: Option<&TurnItem>,
) {
    if item.id().is_some_and(|id| !id.is_empty()) {
        return;
    }

    let active_item_id = active_item
        .map(|item| ResponseItemId::from_server(item.id()))
        .filter(|item_id| !item_id.is_empty());
    item.set_id(active_item_id);
    Session::assign_missing_response_item_id(item);
}

fn append_partial_reasoning_text(parts: &mut Vec<String>, index: i64, delta: &str) {
    let Ok(index) = usize::try_from(index) else {
        return;
    };
    if let Some(part) = parts.get_mut(index) {
        part.push_str(delta);
    } else if index == parts.len() {
        parts.push(delta.to_string());
    }
}

fn apply_partial_agent_message_delta(
    item: &mut TurnItem,
    event: &AgentMessageContentDeltaEvent,
) {
    let TurnItem::AgentMessage(message) = item else {
        return;
    };
    if !event.delta.is_empty() {
        match message.content.last_mut() {
            Some(codex_protocol::items::AgentMessageContent::Text { text }) => {
                text.push_str(&event.delta);
            }
            None => message
                .content
                .push(codex_protocol::items::AgentMessageContent::Text {
                    text: event.delta.clone(),
                }),
        }
    }
}

async fn emit_streamed_assistant_text_delta(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    item_id: &str,
    delta: String,
) -> Option<AgentMessageContentDeltaEvent> {
    if delta.is_empty() {
        return None;
    }
    let event = AgentMessageContentDeltaEvent {
        thread_id: sess.thread_id.to_string(),
        turn_id: turn_context.sub_id.clone(),
        item_id: item_id.to_string(),
        delta,
    };
    sess.send_event(
        turn_context,
        EventMsg::AgentMessageContentDelta(event.clone()),
    )
    .await;
    Some(event)
}
