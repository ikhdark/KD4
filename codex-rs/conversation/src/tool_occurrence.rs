//! Order-aware pairing for legacy histories. New provider ID collisions are
//! assigned a fresh durable call ID before dispatch, not rejected or replayed.
use codex_protocol::models::ResponseItem;
use codex_tools::CodeModeToolSearchStatus;
use std::collections::HashMap;

/// Explicit call IDs only. The live recorder uses this before dispatch.
pub fn identity(item: &ResponseItem) -> Option<(u8, bool, &str)> {
    match item {
        ResponseItem::FunctionCall { call_id, .. } => Some((0, true, call_id)),
        ResponseItem::FunctionCallOutput { call_id, .. } => Some((0, false, call_id)),
        ResponseItem::CustomToolCall { call_id, .. } => Some((1, true, call_id)),
        ResponseItem::CustomToolCallOutput { call_id, .. } => Some((1, false, call_id)),
        ResponseItem::ToolSearchCall {
            call_id: Some(call_id),
            ..
        } => Some((2, true, call_id)),
        ResponseItem::ToolSearchOutput {
            call_id: Some(call_id),
            ..
        } => Some((2, false, call_id)),
        _ => None,
    }
}

/// Identity for read-only history matching, not admission of new tool calls.
pub fn history_identity(item: &ResponseItem) -> Option<(u8, bool, &str)> {
    identity(item)
}

/// A synthetic pair repairs wire ordering, not the missing execution receipt.
/// Recognize older normalized history that predates the outcome_unknown flag.
pub fn is_missing_result(item: &ResponseItem) -> bool {
    match item {
        ResponseItem::FunctionCallOutput { call_id, output, .. }
        | ResponseItem::CustomToolCallOutput { call_id, output, .. } => {
            matches!(&output.body, codex_protocol::models::FunctionCallOutputBody::Text(text)
                if text.contains("\"response_missing\"")
                    && serde_json::from_str::<serde_json::Value>(text).is_ok_and(|value| {
                        let details = &value["tool_failure"]["details"];
                        details["response_missing"] == true
                            && details["call_id"].as_str() == Some(call_id.as_str())
                    }))
        }
        ResponseItem::ToolSearchOutput { execution, status, tools, omitted_result_count, .. } => {
            tools.is_empty() && omitted_result_count.is_none()
                && execution == CodeModeToolSearchStatus::EXECUTION
                && status == CodeModeToolSearchStatus::Incomplete.as_str()
        }
        _ => false,
    }
}

pub fn set_call_id(item: &mut ResponseItem, value: String) {
    match item {
        ResponseItem::FunctionCall { call_id, .. }
        | ResponseItem::FunctionCallOutput { call_id, .. }
        | ResponseItem::CustomToolCall { call_id, .. }
        | ResponseItem::CustomToolCallOutput { call_id, .. }
        | ResponseItem::ToolSearchCall {
            call_id: Some(call_id),
            ..
        }
        | ResponseItem::ToolSearchOutput {
            call_id: Some(call_id),
            ..
        } => *call_id = value,
        _ => {}
    }
}

/// An output closes only a unique preceding unmatched call of the same kind.
/// A duplicate outstanding legacy ID is ambiguous, never evidence of success.
pub fn pairs(items: &[ResponseItem]) -> Vec<Option<usize>> {
    let mut pending = HashMap::new();
    let mut pairs = vec![None; items.len()];
    for (index, item) in items.iter().enumerate() {
        let Some((kind, call, id)) = identity(item) else {
            continue;
        };
        if call {
            pending
                .entry((kind, id))
                .and_modify(|old| *old = None)
                .or_insert(Some(index));
        } else if let std::collections::hash_map::Entry::Occupied(entry) = pending.entry((kind, id))
            && let Some(source) = *entry.get()
        {
            // Once two calls overlap, outputs cannot prove which occurrence
            // they settle, so the key stays quarantined for this history.
            entry.remove();
            pairs[source] = Some(index);
            pairs[index] = Some(source);
        }
    }
    pairs
}

pub fn reused_call_ids(items: &[ResponseItem]) -> std::collections::HashSet<&str> {
    let mut seen = std::collections::HashSet::new();
    items
        .iter()
        .filter_map(history_identity)
        .filter_map(|(_, call, id)| (call && !seen.insert(id)).then_some(id))
        .collect()
}
