//! Owns recovering a call's exact recorded arguments.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io;

use codex_protocol::models::ResponseItem;
use serde_json::Value;

use super::InventoryWriter;
use super::ResumeInventoryFilter;

pub(super) struct RecordedArgument {
    index: usize,
    turn_id: Option<String>,
    kind: &'static str,
    name: String,
    text: String,
}

impl RecordedArgument {
    pub(super) fn for_item(index: usize, item: &ResponseItem, call_id: &str, context: Option<&str>) -> Option<Self> {
        let (kind, name, text) = match item {
            ResponseItem::FunctionCall { call_id: id, name, arguments, .. } if id == call_id =>
                ("function_call", name, arguments),
            ResponseItem::CustomToolCall { call_id: id, name, input, .. } if id == call_id =>
                ("custom_tool_call", name, input),
            _ => return None,
        };
        Some(Self {
            index,
            turn_id: item.turn_id().or(context).map(str::to_owned),
            kind,
            name: name.clone(),
            text: text.clone(),
        })
    }
}

/// Exact recorded arguments of the named call (function or custom tool). Read-only; no control grant.
pub(super) fn recorded_call_arguments(
    mut found: Vec<RecordedArgument>,
    operation_turns: &BTreeMap<usize, String>,
    filter: &ResumeInventoryFilter,
    operations: &BTreeMap<String, Value>,
    unresolved_invocations: &[Value],
    budget: &mut InventoryWriter<io::Sink>,
) -> Result<Vec<Value>, String> {
    use sha2::Digest;
    let Some(call_id) = filter.call_id.as_deref() else {
        return Ok(Vec::new());
    };

    // A bare call ID is the exact recovery path even without an inventory row.
    // Additional selectors require a surviving operation or invocation to bind
    // each argument occurrence, rather than revealing every reuse of the ID.
    if filter.parent_cell_id.is_some() || filter.artifact_id.is_some()
        || filter.session_id.is_some() || filter.unresolved_only
    {
        let rollout_index = |record: &Value| {
            usize::try_from(record["rollout_item_index"].as_u64()?).ok()
        };
        let mut selected = unresolved_invocations
            .iter()
            .filter_map(rollout_index)
            .collect::<BTreeSet<_>>();
        for record in operations.values() {
            let Some(index) = rollout_index(record) else { continue };
            // Process checkpoints lack an authoritative originating turn.
            let operation_turn = operation_turns.get(&index).map(String::as_str);
            let mut candidates = found.iter().filter(|call| {
                call.index < index && operation_turn.is_none_or(|turn| call.turn_id.as_deref() == Some(turn))
            });
            if let Some(call) = candidates.next()
                && candidates.next().is_none()
            {
                selected.insert(call.index);
            }
        }
        found.retain(|call| selected.contains(&call.index));
    }

    #[derive(serde::Serialize)]
    struct RecordedCallArguments<'a> {
        kind: &'a str,
        rollout_item_index: usize,
        call_id: &'a str,
        name: &'a str,
        bytes: usize,
        sha256: String,
        arguments: &'a str,
    }

    found.into_iter().map(|RecordedArgument { index, kind, name, text, .. }| {
        let record = RecordedCallArguments {
            kind, rollout_item_index: index, call_id, name: &name, bytes: text.len(),
            sha256: hex::encode(sha2::Sha256::digest(text.as_bytes())),
            arguments: &text,
        };
        budget.write_json(&record)?;
        serde_json::to_value(record).map_err(|error| error.to_string())
    }).collect()
}
