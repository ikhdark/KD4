//! Owns which items the model had not consumed when compaction started.

use std::collections::HashSet;

use codex_protocol::models::AgentMessageInputContent;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;

pub(super) fn ambiguous_compaction_calls(
    items: &[ResponseItem],
    pairs: &[Option<usize>],
    output_start: usize,
) -> std::collections::HashSet<usize> {
    let mut next_ambiguous_outputs = std::collections::HashSet::new();
    let mut calls = std::collections::HashSet::new();
    for (index, item) in items.iter().enumerate().rev() {
        let Some((kind, call, id)) = crate::tool_occurrence::identity(item) else {
            continue;
        };
        let key = (kind, id);
        if call {
            if pairs[index].is_none() && next_ambiguous_outputs.contains(&key) {
                calls.insert(index);
            }
        } else if index >= output_start && pairs[index].is_none() {
            next_ambiguous_outputs.insert(key);
        } else {
            next_ambiguous_outputs.remove(&key);
        }
    }
    // An unpaired call can only belong to the next same-kind result, not a
    // later reuse of the ID. Preserve all ambiguous candidates, not a guessed pair.
    calls
}

pub(super) fn is_interruption_boundary(item: &ResponseItem) -> bool {
    use crate::context::ContextualUserFragment;

    // Process-loss recovery appends timing and replay evidence after the marker.
    matches!(item, ResponseItem::Message { role, content, .. }
        if role == "developer" && matches!(content.first(),
            Some(ContentItem::InputText { text }) if crate::context::TurnAborted::matches_text(text)))
}

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::compact) enum ObservationKind {
    Assistant,
    Tool,
    Interruption,
}

pub(in crate::compact) fn source_observations(
    items: &[ResponseItem],
    window_start: usize,
    projected_items: &[ResponseItem],
) -> Vec<(usize, ObservationKind, ResponseItem)> {
    // Expired advice is developer-only: it cannot change call pairing, model
    // boundaries, or summary identity. Select in the source index space before
    // cloning, then apply the history owner's exact advice-retention predicate.
    let end = compaction_tail_start(items);
    let pairs = crate::tool_occurrence::pairs(items);
    let ambiguous_calls = ambiguous_compaction_calls(items, &pairs, end);
    let trimmed = !std::ptr::eq(items, projected_items);
    crate::context_manager::current_turn_advice_items(items)
        .filter_map(|(index, item)| {
            // A search receipt can replace even an unread output for request fit.
            // Its hash alone cannot restore the original result set.
            if trimmed
                && matches!(item, ResponseItem::ToolSearchOutput { .. })
                && projected_items.get(index) != Some(item)
            {
                return Some((index, ObservationKind::Tool, item.clone()));
            }
            // A tail phase checkpoint still retires consumed outputs above it;
            // a pinned summarizer input applies it as sampling did.
            if (index >= end && crate::tool_history::phase_checkpoint_ids(item).is_none())
                || pairs[index].is_some_and(|paired| index < end && paired >= end)
                || ambiguous_calls.contains(&index)
            {
                return None;
            }
            // Earlier handoffs have their own archives. Carried tool results
            // and interruption boundaries are archived only on consumption,
            // even when they precede the previous opaque checkpoint.
            let kind = match item {
                ResponseItem::Message { role, .. } if role == "assistant" && index >= window_start =>
                    ObservationKind::Assistant,
                _ if is_interruption_boundary(item) => ObservationKind::Interruption,
                _ if compaction_output_call_id(item).is_some() => ObservationKind::Tool,
                _ => return None,
            };
            Some((index, kind, item.clone()))
        })
        .collect()
}

pub(super) fn compaction_tail_start(items: &[ResponseItem]) -> usize {
    items
        .iter()
        .rposition(is_compaction_model_generated_item)
        .map_or(0, |index| index + 1)
}

/// Last-resort summarizer view only. These inputs arrived after the model's
/// last response. The checkpoint carries them independently, inline or with
/// exact recovery, so they need not also fit in the summarization request.
pub(in crate::compact) fn defer_unread_compaction_items(items: &[ResponseItem]) -> Option<Vec<ResponseItem>> {
    const DEFERRED: &str = r#"{"unread_result_deferred_to_checkpoint":true,"outcome_unknown":true,"retry_safe":false}"#;

    let start = compaction_tail_start(items);
    if start == 0 || start == items.len() {
        return None;
    }
    let pairs = crate::tool_occurrence::pairs(items);
    let reused = crate::tool_occurrence::reused_call_ids(items);
    let mut changed = false;
    let mut tail = Vec::new();
    for (index, item) in items.iter().enumerate().skip(start) {
        // Don't synthesize agent speech. Native messages keep their original
        // authors, recipients and omission accounting in the retained input.
        if matches!(item, ResponseItem::AgentMessage { content, .. }
            if content.iter().all(|part| matches!(part, AgentMessageInputContent::InputText { .. })))
        {
            changed = true;
            continue;
        }
        let mut view = item.clone();
        if pairs[index].is_some()
            && !crate::tool_occurrence::is_missing_result(item)
            && let Some((id, text)) = crate::tool_history::canonical_textual_output_identity(item)
            && !reused.contains(id)
            && text.len() > DEFERRED.len()
            && let ResponseItem::FunctionCallOutput { output, .. }
                | ResponseItem::CustomToolCallOutput { output, .. } = &mut view
        {
            crate::tool_history::replace_model_visible_output_text(&mut output.body, DEFERRED.into());
            changed = true;
        }
        tail.push(view);
    }
    changed.then(|| items[..start].iter().cloned().chain(tail).collect())
}

pub(super) fn compaction_tail_dependencies(items: &[ResponseItem], tail_start: usize) -> HashSet<usize> {
    let pairs = crate::tool_occurrence::pairs(items);
    let mut calls = ambiguous_compaction_calls(items, &pairs, tail_start);
    calls.extend(
        pairs[tail_start..]
            .iter()
            .flatten()
            .copied()
            .filter(|&index| index < tail_start),
    );
    calls
}

pub(in crate::compact) fn compaction_output_call_id(item: &ResponseItem) -> Option<&str> {
    let (_, call, id) = crate::tool_occurrence::identity(item)?;
    (!call).then_some(id)
}

pub(in crate::compact) fn is_compaction_model_generated_item(item: &ResponseItem) -> bool {
    match item {
        ResponseItem::Message { role, .. } => role == "assistant",
        ResponseItem::Reasoning { .. }
        | ResponseItem::FunctionCall { .. }
        | ResponseItem::ToolSearchCall { .. }
        | ResponseItem::ImageGenerationCall { .. }
        | ResponseItem::CustomToolCall { .. } => true,
        // The installer puts the opaque checkpoint after the unread tail.
        // A second compaction is not evidence of ordinary sampling in between.
        ResponseItem::Compaction { .. }
        | ResponseItem::CompactionTrigger { .. }
        | ResponseItem::ConfigurationUpdate { .. }
        | ResponseItem::AdditionalTools { .. }
        | ResponseItem::FunctionCallOutput { .. }
        | ResponseItem::ToolSearchOutput { .. }
        | ResponseItem::CustomToolCallOutput { .. }
        | ResponseItem::AgentMessage { .. }
        | ResponseItem::Other => false,
    }
}
