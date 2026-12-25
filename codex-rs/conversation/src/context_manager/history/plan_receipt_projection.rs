//! Owns the collapse of superseded update_plan receipts in reset prompts.

use std::collections::BTreeSet;

use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::ResponseItem;

const PLAN_IN_TOOL_OUTPUT: &str = "authoritative current plan is in the tool output";

pub(super) fn project_update_plan_history(items: &mut Vec<ResponseItem>) {
    let counterparts = crate::tool_occurrence::pairs(items);
    let update_calls = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| match item {
            ResponseItem::FunctionCall {
                name,
                namespace: None,
                call_id,
                ..
            } if name == "update_plan" => Some((index, call_id.clone())),
            _ => None,
        })
        .collect::<Vec<_>>();
    // Rejections/cancellation after an accepted update remain verbatim. They
    // must not resurrect every obsolete checklist in compaction input.
    let latest = update_calls.iter().rev().find_map(|(call_index, _)| {
        let output_index = counterparts[*call_index]?;
        let item = &items[output_index];
        let ResponseItem::FunctionCallOutput { output, .. } = item else {
            return None;
        };
        if output.success == Some(false) {
            return None;
        }
        let FunctionCallOutputBody::Text(text) = &output.body else {
            return None;
        };
        let value: serde_json::Value = serde_json::from_str(text).ok()?;
        value.get("current_plan").filter(|plan| plan.is_object())?;
        Some((*call_index, output_index, value))
    });
    let Some((latest_call_index, latest_output_index, mut authoritative_output)) = latest else {
        return;
    };
    // The relay preserves dispatch order, not durable plan-publication
    // order. Distinct status updates from the same sampling step can both
    // commit. Overlapping successful calls therefore have no authoritative
    // order in the model-visible transcript; leave their receipts unchanged.
    if update_calls.iter().any(|(call_index, _)| {
        *call_index != latest_call_index
            && *call_index < latest_output_index
            && counterparts[*call_index].is_none_or(|output_index| {
                output_index > latest_call_index
                    && matches!(&items[output_index], ResponseItem::FunctionCallOutput { output, .. }
                        if output.success != Some(false))
            })
    }) {
        return;
    }
    let Some(output_object) = authoritative_output.as_object_mut() else {
        return;
    };
    output_object.remove("normalized_plan");
    output_object.insert(
        "superseded_updates".to_string(),
        serde_json::json!(
            update_calls
                .iter()
                .filter(|(index, _)| *index < latest_call_index)
                .count()
        ),
    );

    let mut projected_call = items[latest_call_index].clone();
    let ResponseItem::FunctionCall { arguments, .. } = &mut projected_call else {
        return;
    };
    *arguments = serde_json::json!({
        "projected": PLAN_IN_TOOL_OUTPUT
    })
    .to_string();
    let mut projected_output = items[latest_output_index].clone();
    let ResponseItem::FunctionCallOutput { output, .. } = &mut projected_output else {
        return;
    };
    output.body = FunctionCallOutputBody::Text(authoritative_output.to_string());

    let update_item_indices = update_calls
        .iter()
        .filter_map(|(index, _)| {
            if *index > latest_call_index {
                return None;
            }
            let output_index = counterparts[*index]?;
            let accepted = {
                let item = &items[output_index];
                let ResponseItem::FunctionCallOutput { output, .. } = item else {
                    return None;
                };
                output.success != Some(false)
                    && output.body.to_text().is_some_and(|text| {
                        serde_json::from_str::<serde_json::Value>(&text)
                            .is_ok_and(|value| value["current_plan"].is_object())
                    })
            };
            accepted.then_some([*index, output_index])
        })
        .flatten()
        .collect::<BTreeSet<_>>();
    let mut index = 0;
    let mut retained = 0;
    let mut insertion_index = 0;
    items.retain(|_| {
        if index == latest_call_index {
            insertion_index = retained;
        }
        let belongs_to_update_plan = update_item_indices.contains(&index);
        index += 1;
        retained += usize::from(!belongs_to_update_plan);
        !belongs_to_update_plan
    });
    items.splice(
        insertion_index..insertion_index,
        [projected_call, projected_output],
    );
}
