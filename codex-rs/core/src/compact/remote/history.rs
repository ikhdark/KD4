//! Request trimming and retained history around opaque remote checkpoints.

use std::collections::HashMap;

use crate::compact::build_compaction_initial_context;
use crate::compact::insert_compaction_initial_context;
use crate::context::world_state::WorldState;
use crate::context::world_state::WorldStateSnapshot;
use crate::context_manager::ContextManager;
use crate::context_manager::estimate_item_token_count;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tool_history::ToolSearchReceiptV1 as RemoteToolSearchReceiptV1;
use crate::tool_history::response_item_has_valid_tool_history_receipt;
use crate::tool_history::tool_search_receipt_id as remote_tool_search_receipt_id;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::ResponseItem;
use codex_utils_output_truncation::approx_token_count;
use sha2::Digest;
use sha2::Sha256;

pub(crate) const REMOTE_COMPACTION_TRANSPORT_RESERVE_TOKENS: i64 = 512;
const TOOL_SEARCH_RECEIPT_KIND: &str = "tool_search_receipt";
const TOOL_SEARCH_RECEIPT_MAX_TOKENS: usize = 256;
const TOOL_SEARCH_ARGUMENT_VALUE_MAX_TOKENS: usize = 64;

pub(crate) async fn process_compacted_history_with_retained_input(
    sess: &Session,
    turn_context: &TurnContext,
    checkpoint: ResponseItem,
    mut retained_input: Vec<ResponseItem>,
    world_state: &WorldState,
) -> codex_protocol::error::Result<(
    Vec<ResponseItem>,
    Option<WorldStateSnapshot>,
    Vec<codex_protocol::protocol::ContextFragmentDigest>,
)> {
    // Keep the current initial context before the retained tail and checkpoint.
    let (initial_context, world_state_baseline, fragment_digests) =
        build_compaction_initial_context(sess, turn_context, world_state).await;
    if !crate::compact::has_authoritative_task_state_context(&initial_context)
        && let Some(plan) = crate::compact::recovery::retained_plan_context(sess).await?
    {
        retained_input.push(plan);
    }

    retained_input.push(checkpoint);
    let history = sess.clone_history().await;
    let tool_history = history.tool_history_state();
    let mut reference_items = history.raw_items().to_vec();
    reference_items.extend(retained_input.iter().cloned());
    // Failure must reach the installer: the original history is not a new checkpoint.
    let artifact_pin_payload = sess
        .compaction_artifact_pins(&tool_history, &reference_items)
        .await?;
    let compacted_history =
        append_remote_compaction_artifact_pins(retained_input, artifact_pin_payload);
    Ok((
        insert_compaction_initial_context(compacted_history, initial_context),
        world_state_baseline,
        fragment_digests,
    ))
}

fn append_remote_compaction_artifact_pins(
    mut history: Vec<ResponseItem>,
    artifact_pin_payload: Option<String>,
) -> Vec<ResponseItem> {
    if let Some(text) = artifact_pin_payload {
        let mut item = crate::compact::compaction_context_message(text);
        crate::stable_context::mark_trusted_stable_context_item(&mut item);
        history.push(item);
    }
    history
}

fn item_has_recoverable_artifact_reference(item: &ResponseItem) -> bool {
    response_item_has_valid_tool_history_receipt(item)
}

fn remote_tool_search_receipt_group(
    items: &[ResponseItem],
    group: &[usize],
    complete: bool,
) -> Option<(usize, ResponseItem, ResponseItem)> {
    let call = group.iter().find_map(|index| match &items[*index] {
        call @ ResponseItem::ToolSearchCall { .. } => Some(call),
        _ => None,
    })?;
    let (output_index, output) = group.iter().find_map(|index| match &items[*index] {
        output @ ResponseItem::ToolSearchOutput { .. } => Some((*index, output)),
        _ => None,
    })?;
    let ResponseItem::ToolSearchCall {
        id: call_item_id,
        call_id: Some(call_id),
        status: call_status,
        execution: call_execution,
        arguments,
        internal_chat_message_metadata_passthrough: call_metadata,
    } = call
    else {
        return None;
    };
    let ResponseItem::ToolSearchOutput {
        id: output_item_id,
        call_id: Some(output_call_id),
        status,
        execution,
        tools,
        omitted_result_count,
        internal_chat_message_metadata_passthrough: output_metadata,
    } = output
    else {
        return None;
    };
    if output_call_id != call_id {
        return None;
    }
    let prior_receipt = tools.first().and_then(parse_remote_tool_search_receipt);
    if tools.len() == 1
        && tools[0].get("type").and_then(serde_json::Value::as_str)
            == Some(TOOL_SEARCH_RECEIPT_KIND)
        && !prior_receipt.as_ref().is_some_and(|receipt| {
            receipt.is_valid(call_id, status, execution)
        })
    {
        return None;
    }
    let result_set_sha256 = match prior_receipt.as_ref() {
        Some(receipt) => receipt.result_set_sha256.clone(),
        None => hex::encode(Sha256::digest(serde_json::to_vec(tools).ok()?)),
    };
    let ordered_tool_identities = match &prior_receipt {
        Some(receipt) => receipt.ordered_tool_identities.clone(),
        None => tools
            .iter()
            .map(codex_tools::LoadableToolSpec::callable_names_from_value)
            .collect::<Option<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect::<Vec<_>>(),
    };
    let total_identity_count =
        prior_receipt
            .as_ref()
            .map_or(ordered_tool_identities.len(), |receipt| {
                receipt
                    .ordered_tool_identities
                    .len()
                    .saturating_add(receipt.omitted_identity_count)
            });
    let result_count = prior_receipt
        .as_ref()
        .map_or(tools.len(), |receipt| receipt.result_count);
    // Old receipts may contain container names: never upgrade that lost knowledge.
    let callable_count = prior_receipt
        .as_ref()
        .map_or(Some(total_identity_count), |receipt| receipt.callable_count);
    let receipt_arguments = prior_receipt.as_ref().map_or_else(
        || compact_tool_search_arguments(arguments),
        |receipt| receipt.arguments.clone(),
    );
    let prior_omitted_result_count = prior_receipt
        .as_ref()
        .and_then(|receipt| receipt.omitted_result_count)
        .or(*omitted_result_count);
    // Serialized size grows with the retained prefix: receipt IDs have fixed
    // width and each JSON string costs more than a decimal-count digit change.
    // Keep the largest fitting prefix without rebuilding every shorter prefix.
    let mut lower = 0;
    let mut upper = ordered_tool_identities.len();
    let mut retained = upper;
    let mut best = None;
    let receipt = loop {
        let complete = complete
            && prior_receipt
                .as_ref()
                .is_none_or(|receipt| receipt.complete)
            && status == "completed"
            && prior_omitted_result_count.unwrap_or(0) == 0;
        let omitted_identity_count = total_identity_count.saturating_sub(retained);
        let receipt_id = remote_tool_search_receipt_id(
            call_id,
            status,
            execution,
            &receipt_arguments,
            &result_set_sha256,
            result_count,
            callable_count,
            prior_omitted_result_count,
            complete,
            omitted_identity_count,
            &ordered_tool_identities[..retained],
        );
        let receipt = RemoteToolSearchReceiptV1 {
            version: prior_receipt.as_ref().map_or(
                crate::tool_history::TOOL_SEARCH_RECEIPT_VERSION,
                |receipt| receipt.version,
            ),
            receipt_id,
            call_id: call_id.clone(),
            status: status.clone(),
            execution: execution.clone(),
            arguments: receipt_arguments.clone(),
            result_set_sha256: result_set_sha256.clone(),
            result_count,
            callable_count,
            omitted_result_count: prior_omitted_result_count,
            complete,
            ordered_tool_identities: ordered_tool_identities[..retained].to_vec(),
            omitted_identity_count,
        };
        let rendered = serde_json::to_string(&receipt).ok()?;
        if approx_token_count(&rendered) <= TOOL_SEARCH_RECEIPT_MAX_TOKENS {
            if retained == upper {
                break receipt;
            }
            best = Some(receipt);
            lower = retained + 1;
        } else if retained == 0 {
            return None;
        } else {
            upper = retained - 1;
        }
        if lower > upper {
            break best?;
        }
        retained = lower + (upper - lower) / 2;
    };
    let receipt_value = serde_json::to_value(&receipt).ok()?;
    let bounded_call = ResponseItem::ToolSearchCall {
        id: call_item_id.clone(),
        call_id: Some(call_id.clone()),
        status: call_status.clone(),
        execution: call_execution.clone(),
        arguments: receipt_arguments,
        internal_chat_message_metadata_passthrough: call_metadata.clone(),
    };
    let receipt_output = ResponseItem::ToolSearchOutput {
        id: output_item_id.clone(),
        call_id: Some(call_id.clone()),
        status: status.clone(),
        execution: execution.clone(),
        tools: vec![serde_json::json!({
            "type": TOOL_SEARCH_RECEIPT_KIND,
            "receipt": receipt_value,
        })],
        omitted_result_count: receipt.omitted_result_count,
        internal_chat_message_metadata_passthrough: output_metadata.clone(),
    };
    Some((output_index, bounded_call, receipt_output))
}

fn parse_remote_tool_search_receipt(
    value: &serde_json::Value,
) -> Option<RemoteToolSearchReceiptV1> {
    (value.get("type")?.as_str()? == TOOL_SEARCH_RECEIPT_KIND)
        .then(|| serde_json::from_value(value.get("receipt")?.clone()).ok())
        .flatten()
}

fn compact_tool_search_arguments(arguments: &serde_json::Value) -> serde_json::Value {
    let mut compact = serde_json::Map::new();
    for key in ["query", "namespace", "limit", "cursor"] {
        if let Some(value) = arguments.get(key) {
            let serialized = value.to_string();
            if approx_token_count(&serialized) > TOOL_SEARCH_ARGUMENT_VALUE_MAX_TOKENS {
                compact.insert(
                    format!("{key}_sha256"),
                    serde_json::Value::String(hex::encode(Sha256::digest(serialized.as_bytes()))),
                );
            } else {
                compact.insert(key.to_string(), value.clone());
            }
        }
    }
    if compact.is_empty() {
        serde_json::json!({
            "arguments_sha256": hex::encode(Sha256::digest(arguments.to_string().as_bytes()))
        })
    } else {
        serde_json::Value::Object(compact)
    }
}

pub(super) fn remote_compaction_input_limit(model_context_window: i64) -> i64 {
    model_context_window.saturating_sub(REMOTE_COMPACTION_TRANSPORT_RESERVE_TOKENS)
}

pub(crate) fn trim_function_call_history_to_fit_context_window_for_prompt(
    history: &mut ContextManager,
    turn_context: &TurnContext,
    base_instructions: &BaseInstructions,
    prepared_items: Option<&[ResponseItem]>,
    request_overhead_tokens: i64,
    observation_id: Option<u64>,
) -> (usize, i64) {
    let Some(context_window) = turn_context.model_context_window() else {
        return (0, 0);
    };
    let mut estimated_tokens =
        i128::try_from(approx_token_count(&base_instructions.text)).unwrap_or(i128::MAX);
    estimated_tokens = estimated_tokens.saturating_add(i128::from(request_overhead_tokens));
    let measured_items = prepared_items.unwrap_or_else(|| history.raw_items());
    for item_tokens in measured_items.iter().map(estimate_item_token_count) {
        estimated_tokens = estimated_tokens.saturating_add(i128::from(item_tokens));
    }
    let estimated_tokens_before = estimated_tokens;
    let context_window = i128::from(remote_compaction_input_limit(context_window));
    if let Some(id) = observation_id {
        use std::io::Write;
        let value = serde_json::json!({
            "phase": "trim_budget", "id": id,
            "local_trim_tokens": estimated_tokens.to_string(),
            "effective_window": context_window.to_string(),
        });
        let _ = writeln!(std::io::stderr().lock(), "kdr_compaction_budget {value}");
    }
    if estimated_tokens < context_window {
        return (0, 0);
    }
    let receipt_index = crate::tool_occurrence::pairs(history.raw_items());
    let reused = crate::tool_occurrence::reused_call_ids(history.raw_items());
    let prepared_outputs = prepared_items.map(|items| {
        items
            .iter()
            .filter_map(|item| {
                let (kind, is_call, call_id) = crate::tool_occurrence::identity(item)?;
                (!is_call).then_some(((kind, call_id), item))
            })
            .collect::<HashMap<_, _>>()
    });
    let mut replacements = Vec::new();

    for index in (0..history.raw_items().len()).rev() {
        if estimated_tokens < context_window {
            break;
        }
        let raw_item = &history.raw_items()[index];
        if crate::tool_occurrence::identity(raw_item).is_some_and(|(_, _, id)| reused.contains(id))
        {
            continue;
        }
        let current_model_item = if let Some(prepared_outputs) = prepared_outputs.as_ref() {
            let Some((kind, is_call, call_id)) = crate::tool_occurrence::identity(raw_item) else {
                continue;
            };
            if is_call {
                continue;
            }
            let Some(item) = prepared_outputs.get(&(kind, call_id)) else {
                // The prepared prompt already omitted this raw output, so replacing it cannot
                // reduce the request that is actually about to be sent.
                continue;
            };
            *item
        } else {
            raw_item
        };
        if item_has_recoverable_artifact_reference(current_model_item)
            || matches!(
                current_model_item,
                ResponseItem::ToolSearchOutput { tools, .. }
                    if tools.first().and_then(parse_remote_tool_search_receipt).is_some()
            )
        {
            continue;
        }
        let Some(rewritten_item) =
            rewritten_output_for_context_window(history.raw_items(), &receipt_index, index)
        else {
            continue;
        };
        let rewritten_tokens = estimate_item_token_count(&rewritten_item);
        let current_tokens = estimate_item_token_count(current_model_item);
        // A receipt has fixed metadata overhead. Small raw outputs can be
        // cheaper; never enlarge an already oversized compaction request.
        if rewritten_tokens >= current_tokens {
            continue;
        }
        estimated_tokens = estimated_tokens
            .saturating_sub(i128::from(current_tokens))
            .saturating_add(i128::from(rewritten_tokens));
        replacements.push((index, rewritten_item));
    }

    let rewritten_outputs = replacements.len();
    if let Some(id) = observation_id {
        use std::io::Write;
        let indices = replacements
            .iter()
            .map(|(index, _)| *index)
            .collect::<Vec<_>>();
        let value = serde_json::json!({"phase": "rewrites", "id": id, "indices": indices});
        let _ = writeln!(std::io::stderr().lock(), "kdr_compaction_budget {value}");
    }
    if rewritten_outputs > 0 {
        let mut items = history.raw_items().to_vec();
        for (index, rewritten_item) in replacements {
            items[index] = rewritten_item;
        }
        history.replace(items);
    }

    let estimated_deleted_tokens = estimated_tokens_before.saturating_sub(estimated_tokens);
    let estimated_deleted_tokens = i64::try_from(estimated_deleted_tokens).unwrap_or_else(|_| {
        if estimated_deleted_tokens.is_negative() {
            i64::MIN
        } else {
            i64::MAX
        }
    });
    (rewritten_outputs, estimated_deleted_tokens)
}

fn rewritten_output_for_context_window(
    items: &[ResponseItem],
    receipt_index: &[Option<usize>],
    index: usize,
) -> Option<ResponseItem> {
    let item = items.get(index)?;
    Some(match item {
        ResponseItem::ToolSearchOutput {
            call_id: Some(_), ..
        } => {
            let call_index = receipt_index.get(index).copied().flatten()?;
            let (_, _, output) =
                remote_tool_search_receipt_group(items, &[call_index, index], false)?;
            output
        }
        _ => return None,
    })
}
