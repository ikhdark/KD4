//! Owns paged listing of stored keys.

use super::super::DEFAULT_LIST_KEYS_LIMIT;
use super::super::MAX_LIST_KEYS_LIMIT;
use super::super::MAX_SESSION_STORED_VALUES;
use super::super::MAX_SESSION_STORED_VALUE_BYTES;
use super::super::RuntimeState;
use super::super::value::throw_type_error;

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum EntryState {
    Committed,
    Staged,
}

const LIST_KEYS_OPTIONS: &str =
    "listKeys accepts only {after?: string, limit?: number}. For the next page use listKeys({after: page.next_after}); stop at null.";

pub(in crate::runtime) fn list_keys_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let options = if args.get(0).is_undefined() {
        serde_json::json!({})
    } else {
        // A cursor can occupy nearly the entire store. Charge the options
        // envelope and the widest valid page limit separately from the key.
        let framing = br#"{"after":,"limit":18446744073709551615}"#.len();
        match super::super::value::v8_value_to_json_with_limit(
            scope, args.get(0), MAX_SESSION_STORED_VALUE_BYTES + framing,
        ) {
            // Ignoring an unsupported cursor (e.g. offset) silently repeats page one.
            Ok(Some(value))
                if value.as_object().is_some_and(|options| {
                    options.keys().all(|key| matches!(key.as_str(), "after" | "limit"))
                }) =>
            {
                value
            }
            _ => {
                throw_type_error(
                    scope,
                    LIST_KEYS_OPTIONS,
                );
                return;
            }
        }
    };
    let after = options.get("after").and_then(serde_json::Value::as_str);
    let limit = options
        .get("limit")
        .map_or(Some(DEFAULT_LIST_KEYS_LIMIT), serde_json::Value::as_u64);
    // A page larger than the ceiling is clamped, not rejected: the result
    // carries `next_after`, so the caller still reaches every key, and the
    // sibling `max_output_tokens` ceiling in the same contract clamps too.
    // Rejecting instead aborted the whole cell, discarding unrelated work
    // batched after the call. Zero and non-integers remain type errors: no page
    // size satisfies them, so clamping would answer a different question.
    let Some(limit) = limit
        .filter(|limit| *limit > 0)
        .map(|limit| limit.min(MAX_LIST_KEYS_LIMIT))
    else {
        throw_type_error(
            scope,
            &format!(
                "listKeys limit must be a positive integer; it is capped at {MAX_LIST_KEYS_LIMIT}"
            ),
        );
        return;
    };
    if options.get("after").is_some() && after.is_none() {
        throw_type_error(scope, "listKeys after must be a string");
        return;
    }
    let Some(state) = scope.get_slot_mut::<RuntimeState>() else {
        return;
    };
    // Enumeration observes absence too; reject phantom writes on commit.
    state.stored_value_reads = None;
    // Retain only the page and its lookahead, borrowing keys until selection
    // finishes. Small-page enumeration must not clone/sort the whole suffix.
    let page_len = limit as usize;
    let mut selected = std::collections::BinaryHeap::with_capacity(page_len + 1);
    for key in state
        .stored_values
        .keys()
        .filter(|key| after.is_none_or(|after| key.as_str() > after))
    {
        if selected.len() <= page_len {
            selected.push(key);
        } else if let Some(mut largest) = selected.peek_mut()
            && key < *largest
        {
            *largest = key;
        }
    }
    let more = selected.len() > page_len;
    let keys = selected
        .into_sorted_vec()
        .into_iter()
        .take(page_len)
        .cloned()
        .collect::<Vec<_>>();
    // Use admission's cached byte counts, including display recipes. Recovery
    // must not deserialize every retained result just to discover its cost.
    // Align sizes with keys instead of duplicating potentially large key text.
    let (entry_bytes, entries): (Vec<_>, Vec<_>) = keys.iter().map(|key| {
        let value = &state.stored_values[key];
        let status = if state.stored_value_writes.contains_key(key) {
            EntryState::Staged
        } else {
            EntryState::Committed
        };
        let mut entry = serde_json::json!({
            "type": value.value_type,
            "state": status,
            "producer_cell": value.producer_cell,
            "sources": value.sources,
        });
        if let Some(parameters) = value.function_source()
            .and_then(|source| codex_code_mode_protocol::function_parameters(&source))
        {
            entry["parameters"] = parameters.into();
        }
        (value.bytes, entry)
    }).unzip();
    let result = serde_json::json!({
        "next_after": if more { keys.last().cloned() } else { None }, "keys": keys,
        "entry_bytes": entry_bytes,
        "entries": entries,
        "usage": {"entries": state.stored_values.len(), "bytes": state.total_stored_value_bytes,
            "entry_limit": MAX_SESSION_STORED_VALUES, "byte_limit": MAX_SESSION_STORED_VALUE_BYTES},
    });
    if let Some(value) = super::super::value::serialized_json_to_v8(scope, &result.to_string()) {
        retval.set(value);
    }
}
