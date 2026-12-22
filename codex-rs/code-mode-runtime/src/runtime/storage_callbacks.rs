use super::DEFAULT_LIST_KEYS_LIMIT;
use super::MAX_LIST_KEYS_LIMIT;
use super::MAX_SESSION_STORED_VALUE_BYTES;
use super::MAX_SESSION_STORED_VALUES;
use super::RuntimeState;
use super::StoredValue;
use super::stored_value_entry_bytes;
use super::stored_value_limit_message;
use super::value::throw_type_error;

/// Private to the workflow closure. One argument hashes UTF-8, two retain
/// a revision, three look it up by its framed key and expected digest.
pub(super) fn snapshot_bytes(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    use sha2::Digest;
    let Ok(input) = v8::Local::<v8::String>::try_from(args.get(0)) else { return };
    let Ok(input) = super::value::bounded_string(scope, input, MAX_SESSION_STORED_VALUE_BYTES) else { return };
    if args.length() == 1 {
        let hash = hex::encode(sha2::Sha256::digest(input.as_bytes()));
        if let Some(hash) = v8::String::new(scope, &hash) { retval.set(hash.into()); }
        return;
    }
    let Ok(path) = v8::Local::<v8::String>::try_from(args.get(1)) else { return };
    let Ok(path) = super::value::bounded_string(scope, path, 128 * 1024) else { return };
    let Some(state) = scope.get_slot::<RuntimeState>() else { return };
    let mut cache = state.preimages.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if args.length() == 2 {
        // The key includes the expected SHA-256; recheck on retrieval.
        let Ok((_, _, hash)) = serde_json::from_str::<(String, String, String)>(&path) else { return };
        if hash != hex::encode(sha2::Sha256::digest(input.as_bytes())) { return }
        cache.retain(|(key, _, _)| *key != path);
        let mut size = cache.iter().map(|(k, _, body)| k.len() + body.len()).sum::<usize>();
        while cache.len() >= 256 || size + input.len() + path.len() > MAX_SESSION_STORED_VALUE_BYTES + 128 * 1024 {
            let Some((key, _, body)) = cache.pop_front() else { return };
            size -= key.len() + body.len();
        }
        cache.push_back((path, hash, input.into()));
        return;
    }
    let Some(index) = cache.iter().position(|(key, hash, _)| *key == input && *hash == path) else { return };
    let Some(entry) = cache.remove(index) else { return };
    let content = std::sync::Arc::clone(&entry.2);
    cache.push_back(entry);
    drop(cache);
    if let Some(text) = v8::String::new(scope, &content) { retval.set(text.into()); }
}

pub(super) fn store_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    _retval: v8::ReturnValue<v8::Value>,
) {
    let key = match args.get(0).to_string(scope) {
        Some(key) => match super::value::bounded_string(scope, key, MAX_SESSION_STORED_VALUE_BYTES)
        {
            Ok(key) => key,
            Err(_) => {
                reject_storage_limit(scope);
                return;
            }
        },
        None => {
            throw_type_error(scope, "store key must be a string");
            return;
        }
    };
    let admission = scope.get_slot::<RuntimeState>().and_then(|state| {
        if (!state.stored_value_writes.contains_key(&key)
            && state.stored_value_writes.len() >= super::MAX_STORED_WRITES)
            || (!state.stored_values.contains_key(&key)
                && state.stored_values.len() >= MAX_SESSION_STORED_VALUES)
        {
            return None;
        }
        let key_bytes = stored_value_entry_bytes(&key, &serde_json::Value::Null).saturating_sub(4);
        MAX_SESSION_STORED_VALUE_BYTES
            .checked_sub(state.total_stored_value_bytes)
            .and_then(|available| {
                available.checked_add(
                    state
                        .stored_values
                        .get(&key)
                        .map_or(0, |stored| stored.bytes),
                )
            })
            .and_then(|available| available.checked_sub(key_bytes))
    });
    let Some(max_bytes) = admission else {
        let entry_limit = scope.get_slot::<RuntimeState>().is_some_and(|state| {
            state.stored_values.len() >= MAX_SESSION_STORED_VALUES && !state.stored_values.contains_key(&key)
        });
        reject_store_admission(scope, entry_limit);
        return;
    };
    let value = args.get(1);
    let serialized = match super::value::v8_value_to_json_with_limit(scope, value, max_bytes) {
        Ok(Some(value)) => value,
        Ok(None) => {
            let kind = value.type_of(scope).to_rust_string_lossy(scope);
            throw_type_error(
                scope,
                &format!("Unable to store {key:?}: {kind} is not a plain JSON-serializable value."),
            );
            return;
        }
        Err(super::value::JsonConversionError::TooLarge) => {
            reject_value_limit(scope, &format!(
                "The value did not fit the {max_bytes}-byte serialization allowance (replacement credit included)."
            ));
            return;
        }
        Err(super::value::JsonConversionError::Invalid(error_text)) => {
            throw_type_error(scope, &error_text);
            return;
        }
    };
    let (presentation, required) =
        super::output_projection::capture_stored_presentation(scope, value).unwrap_or_default();
    if required && presentation.is_none() {
        reject_value_limit(scope, "Required hidden evidence did not fit; the value was not stored.");
        return;
    }
    if scope.is_execution_terminating() {
        return;
    }
    let limit_error = scope.get_slot_mut::<RuntimeState>().and_then(|state| {
        if state.exit_requested {
            return None;
        }
        let plain = StoredValue::new(&key, serialized);
        let mut stored = plain.clone().with_presentation(presentation);
        let previous_bytes = state.stored_values.get(&key).map(|previous| previous.bytes);
        let remaining = MAX_SESSION_STORED_VALUE_BYTES.saturating_sub(
            state
                .total_stored_value_bytes
                .saturating_sub(previous_bytes.unwrap_or(0)),
        );
        // Presentation is optional; never reject an otherwise admissible value
        // merely because its display recipe would exceed the existing limit.
        // Review readbacks and changed sections are reusable data, not an
        // optional display recipe. Reject atomically rather than lose them.
        if stored.bytes > remaining && !required {
            // Prefer the small native extraction records to optional display
            // deltas. Never invent provenance for an unrecognized object.
            let mut records = stored.presentation.as_deref()
                .and_then(serde_json::Value::as_array).cloned().unwrap_or_default();
            records.retain(|record| record.get("extractionTool").is_some());
            stored = if records.is_empty() {
                plain
            } else {
                let compact = plain.clone().with_presentation(Some(serde_json::Value::Array(records)));
                if compact.bytes <= remaining { compact } else { plain }
            };
        }
        let total_bytes = state
            .total_stored_value_bytes
            .checked_sub(previous_bytes.unwrap_or(0))
            .and_then(|total| total.checked_add(stored.bytes));
        // Serialization may run user toJSON methods and reenter storage.
        if (state.stored_value_writes.contains_key(&key)
            || state.stored_value_writes.len() < super::MAX_STORED_WRITES)
            && state.stored_values.len() + usize::from(previous_bytes.is_none())
            <= MAX_SESSION_STORED_VALUES
            && let Some(total_bytes) =
                total_bytes.filter(|total| *total <= MAX_SESSION_STORED_VALUE_BYTES)
        {
            state.total_stored_value_bytes = total_bytes;
            state.stored_values.insert(key.clone(), stored.clone());
            state.stored_value_writes.insert(key, stored);
            return None;
        }

        // Admission is transactional: rejection leaves the previous values and
        // staged writes intact. An uncaught exception still rejects the cell.
        Some((previous_bytes.is_none() && state.stored_values.len() >= MAX_SESSION_STORED_VALUES,
            stored.bytes, remaining))
    });
    if let Some((entry_limit, charge, remaining)) = limit_error {
        if !entry_limit && charge > remaining {
            reject_value_limit(scope, &format!(
                "The full entry including required evidence needs {charge} bytes; {remaining} available."
            ));
        } else {
            reject_store_admission(scope, entry_limit);
        }
    }
}

fn reject_store_admission(scope: &mut v8::PinScope<'_, '_>, entry_limit: bool) {
    if entry_limit && !scope.is_execution_terminating()
        && let Some(state) = scope.get_slot_mut::<RuntimeState>()
    {
        state.storage_limit_rejected = true;
        throw_type_error(scope, &format!(
            "Session storage has {MAX_SESSION_STORED_VALUES} entries; a new key cannot fit. Reuse an existing key or delete only an obsolete one. Preserve results; do not rerun producers."
        ));
    } else {
        reject_storage_limit(scope);
    }
}

fn reject_value_limit(scope: &mut v8::PinScope<'_, '_>, cause: &str) {
    if scope.is_execution_terminating() {
        return;
    }
    let usage = scope.get_slot_mut::<RuntimeState>().map(|state| {
        state.storage_limit_rejected = true;
        format!("{} bytes across {} entries, including staged writes", state.total_stored_value_bytes, state.stored_values.len())
    }).unwrap_or_default();
    throw_type_error(scope, &format!(
        "{} {cause} Usage: {usage}. If the cell fails, none of its staged writes commit.",
        stored_value_limit_message()
    ));
}

fn reject_storage_limit(scope: &mut v8::PinScope<'_, '_>) {
    if scope.is_execution_terminating() {
        return;
    }
    if let Some(state) = scope.get_slot_mut::<RuntimeState>() {
        state.storage_limit_rejected = true;
    }
    throw_type_error(scope, &stored_value_limit_message());
}

pub(super) fn load_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let key = match args.get(0).to_string(scope) {
        Some(key) => match super::value::bounded_string(scope, key, MAX_SESSION_STORED_VALUE_BYTES) {
            Ok(key) => key,
            Err(_) => {
                throw_type_error(scope, "load key exceeds the session storage byte limit");
                return;
            }
        },
        None => {
            throw_type_error(scope, "load key must be a string");
            return;
        }
    };
    if let Some(state) = scope.get_slot_mut::<RuntimeState>()
        && let Some(reads) = state.stored_value_reads.as_mut()
    {
        // Track missing keys too: concurrent creation can invalidate a decision.
        // Bound metadata independently of the size of values loaded by the cell.
        if key.len() > 4096
            || (!reads.contains(&key) && reads.len() >= super::MAX_SESSION_STORED_VALUES)
        {
            state.stored_value_reads = None;
        } else {
            reads.insert(key.clone());
        }
    }
    let value = scope
        .get_slot::<RuntimeState>()
        .and_then(|state| state.stored_values.get(&key))
        .cloned();
    let Some(value) = value else {
        retval.set(v8::undefined(scope).into());
        return;
    };
    let presentation = value.presentation.clone();
    let Some(value) = value
        .serialized
        .as_deref()
        .and_then(|json| super::value::serialized_json_to_v8(scope, json.get()))
    else {
        throw_type_error(scope, "failed to load stored value");
        return;
    };
    if let Some(presentation) = presentation
        && super::output_projection::restore_stored_presentation(scope, value, &presentation)
            .is_none()
    {
        throw_type_error(scope, "failed to restore stored presentation");
        return;
    }
    retval.set(value);
}

pub(super) fn delete_stored_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    if !args.get(0).is_string() {
        throw_type_error(scope, "deleteStored key must be a string");
        return;
    }
    let Some(key) = args.get(0).to_string(scope) else {
        return;
    };
    let key = match super::value::bounded_string(scope, key, MAX_SESSION_STORED_VALUE_BYTES) {
        Ok(key) => key,
        Err(_) => {
            reject_storage_limit(scope);
            return;
        }
    };
    let Some(state) = scope.get_slot_mut::<RuntimeState>() else {
        return;
    };
    // Bound transaction metadata, including deletion of absent keys.
    let deletion = StoredValue::deletion(&key);
    let deletion_bytes = state
        .stored_value_writes
        .iter()
        .filter(|(existing, value)| *existing != &key && value.deleted)
        .fold(deletion.bytes.saturating_sub(b"null".len()), |total, (_, value)| {
            total.saturating_add(value.bytes.saturating_sub(b"null".len()))
        });
    // A tombstone's fixed null marker is bounded by MAX_STORED_WRITES.
    // Charge the encoded keys against the byte quota, not live value space.
    if deletion_bytes > MAX_SESSION_STORED_VALUE_BYTES
        || (!state.stored_value_writes.contains_key(&key)
            && state.stored_value_writes.len() >= super::MAX_STORED_WRITES)
    {
        reject_storage_limit(scope);
        return;
    }
    let previous = state.stored_values.remove(&key);
    if let Some(value) = &previous {
        state.total_stored_value_bytes -= value.bytes;
    }
    state.stored_value_writes.insert(key, deletion);
    retval.set(v8::Boolean::new(scope, previous.is_some()).into());
}

pub(super) fn list_keys_callback(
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
        match super::value::v8_value_to_json_with_limit(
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
                    "listKeys accepts only {after?: string, limit?: number}. For the next page use listKeys({after: page.next_after}); stop at null.",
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
    let entry_bytes = keys
        .iter()
        .map(|key| state.stored_values[key].bytes)
        .collect::<Vec<_>>();
    let result = serde_json::json!({
        "next_after": if more { keys.last().cloned() } else { None }, "keys": keys,
        "entry_bytes": entry_bytes,
        "usage": {"entries": state.stored_values.len(), "bytes": state.total_stored_value_bytes,
            "entry_limit": MAX_SESSION_STORED_VALUES, "byte_limit": MAX_SESSION_STORED_VALUE_BYTES},
    });
    if let Some(value) = super::value::serialized_json_to_v8(scope, &result.to_string()) {
        retval.set(value);
    }
}

/// Enumerate only the bounded, versioned search-helper namespace. Do not
/// convert retained result bodies back to V8 just to reclaim their quota.
pub(super) fn expired_search_keys_callback(
    scope: &mut v8::PinScope<'_, '_>,
    args: v8::FunctionCallbackArguments,
    mut retval: v8::ReturnValue<v8::Value>,
) {
    let Some(now) = args.get(0).integer_value(scope).and_then(|now| u64::try_from(now).ok()) else {
        return;
    };
    let Some(state) = scope.get_slot::<RuntimeState>() else { return; };
    #[derive(serde::Deserialize)]
    struct LegacyTraversalExpiry {
        version: u64,
        expires_at: u64,
    }
    let keys: Vec<_> = state.stored_values.iter().filter(|(key, value)| {
        if let Some(id) = key.strip_prefix("__search_files_v1_") {
            // Legacy keys have no time prefix. Read only expiry metadata, not
            // the result into V8 or an owned JSON value.
            return !id.is_empty()
                && id.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
                && value.serialized.as_ref().is_some_and(|raw| {
                    serde_json::from_str::<LegacyTraversalExpiry>(raw.get())
                        .is_ok_and(|meta| meta.version == 1 && meta.expires_at <= now)
                });
        }
        key.strip_prefix("__search_files_v2_")
            .and_then(|rest| rest.split_once('_'))
            .is_some_and(|(expiry, nonce)| {
                expiry.len() == 13 && !nonce.is_empty()
                    && nonce.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
                    && expiry.parse::<u64>().is_ok_and(|expiry| expiry <= now)
            })
    }).map(|(key, _)| key.clone()).collect();
    let result = v8::Array::new(scope, 0);
    for (index, key) in keys.into_iter().enumerate() {
        let Some(key) = v8::String::new(scope, &key) else { return; };
        if result.set_index(scope, index as u32, key.into()) != Some(true) { return; }
    }
    retval.set(result.into());
}
