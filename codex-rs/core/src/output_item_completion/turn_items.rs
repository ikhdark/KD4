//! Owns converting a model response item into a finalized turn item.

use codex_extension_api::ExtensionData;
use codex_protocol::ResponseItemId;
use codex_protocol::items::AgentMessageContent;
use codex_protocol::items::AgentMessageItem;
use codex_protocol::items::TurnItem;
use codex_protocol::models::MessagePhase;
use codex_protocol::models::ResponseItem;
use codex_turn_timing::raw_assistant_output_text_from_item;
use tracing::debug;
use tracing::warn;

use crate::parse_turn_item;
use crate::session::session::Session;
use super::mailbox_deferral::defers_mailbox_delivery;

pub(crate) async fn apply_turn_item_contributors(
    sess: &Session,
    turn_store: &ExtensionData,
    item: &mut TurnItem,
) {
    let contributors = sess.services.extensions.turn_item_contributors().to_vec();
    for contributor in contributors {
        if let Err(err) = contributor
            .contribute(&sess.services.thread_extension_data, turn_store, item)
            .await
        {
            warn!(target: super::LOG_TARGET, "turn item contributor failed: {err}");
        }
    }
}

pub(crate) enum TurnItemContributorPolicy<'a> {
    Skip,
    Run(&'a ExtensionData),
}

#[derive(Debug)]
pub(crate) struct FinalizedTurnItem {
    pub(crate) turn_item: TurnItem,
    pub(crate) facts: FinalizedTurnItemFacts,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct FinalizedTurnItemFacts {
    pub(crate) last_agent_message: Option<String>,
    pub(crate) assistant_output: Option<FinalizedAssistantOutput>,
    pub(crate) defers_mailbox_delivery_to_next_turn: bool,
}

/// Completed, contributed client-visible output, never a streaming prefix.
#[derive(Clone, Debug)]
pub(crate) struct FinalizedAssistantOutput {
    pub(crate) item_id: String,
    pub(crate) phase: Option<MessagePhase>,
    pub(crate) text: String,
}

pub(super) fn assistant_message_text(message: &AgentMessageItem) -> String {
    message
        .content
        .iter()
        .map(|part| match part {
            AgentMessageContent::Text { text } => text.as_str(),
        })
        .collect()
}

pub(crate) async fn finalize_non_tool_response_item(
    sess: &Session,
    contributor_policy: TurnItemContributorPolicy<'_>,
    item: &ResponseItem,
) -> Option<FinalizedTurnItem> {
    let turn_item = handle_non_tool_response_item(sess, contributor_policy, item).await?;
    let mut assistant_output = None;
    let (last_agent_message, defers_mailbox_delivery_to_next_turn) = match &turn_item {
        TurnItem::AgentMessage(agent_message) => {
            let combined = assistant_message_text(agent_message);
            assistant_output = Some(FinalizedAssistantOutput {
                item_id: agent_message.id.clone(),
                phase: agent_message.phase.clone(),
                text: combined.clone(),
            });
            let last_agent_message = if combined.trim().is_empty() {
                None
            } else {
                Some(combined)
            };
            let defers_mailbox_delivery_to_next_turn =
                defers_mailbox_delivery(agent_message.phase.as_ref(), || last_agent_message.is_some());
            (last_agent_message, defers_mailbox_delivery_to_next_turn)
        }
        _ => (None, false),
    };
    Some(FinalizedTurnItem {
        turn_item,
        facts: FinalizedTurnItemFacts {
            last_agent_message,
            assistant_output,
            defers_mailbox_delivery_to_next_turn,
        },
    })
}

pub(crate) async fn handle_non_tool_response_item(
    sess: &Session,
    contributor_policy: TurnItemContributorPolicy<'_>,
    item: &ResponseItem,
) -> Option<TurnItem> {
    let item_type = match item {
        ResponseItem::AdditionalTools { .. } => "additional_tools",
        ResponseItem::Message { .. } => "message",
        ResponseItem::AgentMessage { .. } => "agent_message",
        ResponseItem::Reasoning { .. } => "reasoning",
        ResponseItem::FunctionCall { .. } => "function_call",
        ResponseItem::ToolSearchCall { .. } => "tool_search_call",
        ResponseItem::FunctionCallOutput { .. } => "function_call_output",
        ResponseItem::CustomToolCall { .. } => "custom_tool_call",
        ResponseItem::CustomToolCallOutput { .. } => "custom_tool_call_output",
        ResponseItem::ToolSearchOutput { .. } => "tool_search_output",
        ResponseItem::ImageGenerationCall { .. } => "image_generation_call",
        ResponseItem::Compaction { .. } => "compaction",
        ResponseItem::ConfigurationUpdate { .. } => "configuration_update",
        ResponseItem::CompactionTrigger { .. } => "compaction_trigger",
        ResponseItem::Other => "other",
    };
    debug!(
        target: super::LOG_TARGET, item_type,
        item_id = item.id().map(ResponseItemId::as_str),
        "Output item"
    );

    match item {
        ResponseItem::Message { .. }
        | ResponseItem::Reasoning { .. }
        | ResponseItem::ImageGenerationCall { .. } => {
            let mut turn_item = parse_turn_item(item)?;
            finalize_turn_item(sess, contributor_policy, &mut turn_item).await;
            Some(turn_item)
        }
        ResponseItem::FunctionCallOutput { .. }
        | ResponseItem::CustomToolCallOutput { .. }
        | ResponseItem::ToolSearchOutput { .. } => {
            debug!(target: super::LOG_TARGET, "unexpected tool output from stream");
            None
        }
        _ => None,
    }
}

pub(crate) async fn finalize_turn_item(
    sess: &Session,
    contributor_policy: TurnItemContributorPolicy<'_>,
    turn_item: &mut TurnItem,
) {
    if let TurnItemContributorPolicy::Run(turn_store) = contributor_policy {
        apply_turn_item_contributors(sess, turn_store, turn_item).await;
    }
    if let TurnItem::AgentMessage(agent_message) = &mut *turn_item {
        let combined = assistant_message_text(agent_message);
        agent_message.content = vec![AgentMessageContent::Text { text: combined }];
    }
}

pub(crate) fn last_assistant_message_from_item(item: &ResponseItem) -> Option<String> {
    raw_assistant_output_text_from_item(item).filter(|text| !text.trim().is_empty())
}
