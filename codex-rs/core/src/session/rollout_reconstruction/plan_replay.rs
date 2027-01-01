//! Owns restoring the plan from its durable records.

use std::collections::HashSet;

use codex_conversation::plan_store::RestoredPlanLineage;
use codex_protocol::plan_tool::UpdatePlanArgs;

use super::super::*;
use super::source_index::SourceIndex;

const PLAN_GAP_ID: &str = "msg_plan_reconstruction_gap";

const PLAN_GAP_TEXT: &str = "A part of the plan's record is missing, so the restored checklist may lack requirements. Compare it with what the user asked for, and add with update_plan what no step covers:";
const MAX_LISTED_REQUESTS: usize = 12;
const MAX_REQUEST_CHARS: usize = 240;

/// The newest requests that the recording still has, oldest first.
fn surviving_requests(rollout_items: &[RolloutItem], discarded: &HashSet<usize>) -> Vec<String> {
    let mut requests = rollout_items.iter().enumerate().rev()
        .filter(|(index, _)| !discarded.contains(index))
        .filter_map(|(_, item)| match item {
            RolloutItem::ResponseItem(ResponseItem::Message { id: Some(id), role, content, .. })
                if role == "user" && crate::event_mapping::is_user_input_item_id(id) =>
            {
                let text = content.iter().filter_map(|part| match part {
                    ContentItem::InputText { text } => Some(text.as_str()),
                    _ => None,
                }).collect::<Vec<_>>().join(" ");
                let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                (!text.is_empty()).then(|| match text.char_indices().nth(MAX_REQUEST_CHARS) {
                    Some((end, _)) => format!("- {}…", &text[..end]),
                    None => format!("- {text}"),
                })
            }
            _ => None,
        })
        .take(MAX_LISTED_REQUESTS).collect::<Vec<_>>();
    requests.reverse();
    requests
}

pub(crate) fn is_plan_reconstruction_notice(item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Message { id: Some(id), role, .. }
        if role == "developer" && id.as_str().strip_prefix(PLAN_GAP_ID)
            .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('_')))
}

/// Refines the plan that the reverse replay found and returns its lineage.
pub(super) fn replay_plan(
    rollout_items: &[RolloutItem],
    source_index: &SourceIndex,
    discarded_history_effect_indexes: &HashSet<usize>,
    plan: &mut Option<UpdatePlanArgs>,
) -> Option<RestoredPlanLineage> {
    // Reuse rollback ownership for the native plan stream. Compaction
    // replaces model history, not the raw owner ledger. A checkpoint copy
    // cannot donate a missing predecessor to this stream.
    let mut plan_lineage = None;
    let mut native_plan = crate::plan_store::PlanHistoryReplay::default();
    let mut latest_native_plan = None;
    let mut latest_owned_plan_event = None;
    if source_index.has_plan_history {
        for (index, item) in rollout_items.iter().enumerate() {
            if discarded_history_effect_indexes.contains(&index) {
                continue;
            }
            match item {
                RolloutItem::ResponseItem(response) => {
                    // Order user input alongside the plan, but only a plan record
                    // can supersede the latest checklist event.
                    native_plan.observe(response);
                    if crate::plan_store::PlanHistoryReplay::is_record(response) {
                        latest_native_plan = Some(index);
                    }
                }
                RolloutItem::Compacted(compacted) => {
                    native_plan.observe_checkpoint(&compacted.replacement_history);
                }
                RolloutItem::EventMsg(EventMsg::PlanUpdate(update)) => {
                    // Unlike tool outputs, these events are emitted while
                    // the publication gate still orders their revisions.
                    latest_owned_plan_event = Some((index, update));
                }
                _ => {}
            }
        }
    }
    let newer_unmatched_event = latest_native_plan.zip(latest_owned_plan_event)
        .filter(|(durable, (event, update))| event > durable && !native_plan.matches_plan_event(update));
    if let Some((selected, lineage)) = native_plan.finish() {
        if let Some((_, (_, update))) = newer_unmatched_event {
            *plan = Some(update.clone());
            plan_lineage = Some(RestoredPlanLineage::with_gap(plan.as_ref()));
        } else if let Some(selected) = selected {
            *plan = Some(selected);
            plan_lineage = Some(lineage);
        } else {
            // A malformed record cannot supply authority for the checklist.
            plan_lineage = Some(RestoredPlanLineage::with_gap(plan.as_ref()));
        }
    }
    plan_lineage
}

pub(super) fn append_plan_gap_notice(
    history: &mut Vec<ResponseItem>,
    plan_lineage: Option<&RestoredPlanLineage>,
    rollout_items: &[RolloutItem],
    discarded: &HashSet<usize>,
) -> Option<ResponseItem> {
    // Compaction preserves integrity notices verbatim, including their IDs, so
    // one notice is enough. A similar user message cannot suppress it.
    if plan_lineage.is_some_and(|lineage| !lineage.is_complete())
        && !history.iter().any(is_plan_reconstruction_notice)
    {
        let requests = surviving_requests(rollout_items, discarded).join("\n");
        let text = format!("<plan_reconstruction_gap>{PLAN_GAP_TEXT}\n{requests}</plan_reconstruction_gap>");
        let notice = ResponseItem::Message {
            id: Some(codex_protocol::ResponseItemId::new(PLAN_GAP_ID)),
            role: "developer".into(),
            content: vec![ContentItem::InputText { text }],
            phase: None,
            internal_chat_message_metadata_passthrough: None,
        };
        history.push(notice.clone());
        return Some(notice);
    }
    None
}
