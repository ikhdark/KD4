use crate::protocol::EventMsg;
use crate::protocol::RolloutItem;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ResponseItem;

/// Whether a rollout `item` should be persisted in rollout files.
pub fn is_persisted_rollout_item(item: &RolloutItem) -> bool {
    match item {
        RolloutItem::ResponseItem(item) => should_persist_response_item(item),
        RolloutItem::InterAgentCommunicationMetadata { .. } => true,
        RolloutItem::EventMsg(ev) => should_persist_event_msg(ev),
        // Persist Codex executive markers so we can analyze flows (e.g., compaction, API turns).
        RolloutItem::Compacted(_)
        | RolloutItem::TurnContext(_)
        | RolloutItem::WorldState(_)
        | RolloutItem::AdditionalContextState { .. }
        | RolloutItem::ToolManifest(_)
        | RolloutItem::ContextReplay { .. }
        | RolloutItem::SamplingBoundary(_)
        | RolloutItem::ReasoningGeneration(_)
        | RolloutItem::SessionDiagnostics(_)
        | RolloutItem::SessionMeta(_) => true,
    }
}

/// Return the rollout items that should be persisted for a live append.
pub fn persisted_rollout_items(items: &[RolloutItem]) -> Vec<RolloutItem> {
    let mut persisted = Vec::new();
    for item in items {
        if is_persisted_rollout_item(item) {
            persisted.push(item.clone());
        }
    }
    persisted
}

/// Whether a `ResponseItem` should be persisted in rollout files.
#[inline]
pub fn should_persist_response_item(item: &ResponseItem) -> bool {
    match item {
        ResponseItem::Message { .. }
        | ResponseItem::AgentMessage { .. }
        | ResponseItem::Reasoning { .. }
        | ResponseItem::FunctionCall { .. }
        | ResponseItem::ToolSearchCall { .. }
        | ResponseItem::FunctionCallOutput { .. }
        | ResponseItem::ToolSearchOutput { .. }
        | ResponseItem::CustomToolCall { .. }
        | ResponseItem::CustomToolCallOutput { .. }
        | ResponseItem::ImageGenerationCall { .. }
        | ResponseItem::Compaction { .. }
        | ResponseItem::ConfigurationUpdate { .. } => true,
        ResponseItem::AdditionalTools { .. }
        | ResponseItem::CompactionTrigger { .. }
        | ResponseItem::Other => false,
    }
}

/// Whether an `EventMsg` should be persisted in rollout files.
#[inline]
pub fn should_persist_event_msg(ev: &EventMsg) -> bool {
    match ev {
        // Raw response records reconstruct model-visible context; item
        // lifecycle events reconstruct the projected turn history.
        EventMsg::ItemCompleted(_) => true,
        // Open tool/compaction lifecycles carry state even if interrupted before
        // a completion. Text and reasoning starts don't need a durable copy.
        EventMsg::ItemStarted(event) => matches!(
            &event.item,
            TurnItem::CommandExecution(_)
                | TurnItem::DynamicToolCall(_)
                | TurnItem::CollabAgentToolCall(_)
                | TurnItem::ImageView(_)
                | TurnItem::FileChange(_)
                | TurnItem::McpToolCall(_)
                | TurnItem::ImageGeneration(_)
                | TurnItem::Extension(_)
                | TurnItem::ContextCompaction(_)
        ),
        EventMsg::TokenCount(_)
        | EventMsg::PlanUpdate(_)
        | EventMsg::ThreadGoalUpdated(_)
        | EventMsg::ThreadRolledBack(_)
        | EventMsg::TurnAborted(_)
        | EventMsg::TurnStarted(_)
        | EventMsg::TurnComplete(_)
        | EventMsg::ImportedTurnClosed(_)
        // These have no completed TurnItem equivalent. Preserve failures and
        // host interventions for replay and diagnosis.
        | EventMsg::Error(_)
        | EventMsg::Warning(_)
        | EventMsg::StreamError(_)
        | EventMsg::ModelReroute(_)
        | EventMsg::ModelVerification(_)
        | EventMsg::HookStarted(_)
        | EventMsg::HookCompleted(_)
        | EventMsg::ThreadSettingsApplied(_)
        | EventMsg::TurnPhaseChanged(_)
        | EventMsg::SafetyBuffering(_)
        | EventMsg::AgentReasoningSectionBreak(_)
        | EventMsg::McpToolCallProgress(_)
        | EventMsg::McpStartupUpdate(_)
        | EventMsg::McpStartupComplete(_)
        | EventMsg::DeprecationNotice(_) => true,

        // Only canonical events above enter new rollouts. Live-only events
        // and historical compatibility mirrors are not new history records.
        _ => false,
    }
}

