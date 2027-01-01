//! Storing, loading or deleting one session value.

mod list_keys;
mod session_fact;
mod snapshot_bytes;
mod own_entries;
mod source_refs;

use super::MAX_SESSION_STORED_VALUE_BYTES;
use super::MAX_SESSION_STORED_VALUES;
use super::RuntimeState;
use super::StoredValue;
use super::stored_functions;
use super::stored_value_entry_bytes;
use super::stored_value_limit_message;
use super::stored_values::STORAGE_LIMIT_ADVICE;
use super::value::throw_type_error;
pub(super) use list_keys::list_keys_callback;
pub(super) use session_fact::session_fact;
pub(super) use snapshot_bytes::snapshot_bytes;
pub(super) use source_refs::source_refs;

const REQUIRED_EVIDENCE_TOO_LARGE: &str =
    "Required hidden evidence did not fit; the value was not stored.";
const STAGED_WRITES_ADVICE: &str = "If the cell fails, none of its staged writes commit.";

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
    if let Some(state) = scope.get_slot_mut::<RuntimeState>() {
        own_entries::make_room(state, &key);
    }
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
    let function = match stored_functions::capture(scope, &key, value, max_bytes) {
        stored_functions::Captured::Data => None,
        stored_functions::Captured::Source(source) => Some(serde_json::Value::String(source)),
        stored_functions::Captured::Refused(reason) => {
            throw_type_error(scope, &format!("Unable to store {key:?}: {reason}"));
            return;
        }
        stored_functions::Captured::TooLarge => {
            reject_value_limit(scope, &format!(
                "The function source did not fit the {max_bytes}-byte serialization allowance (replacement credit included)."
            ));
            return;
        }
    };
    let is_function = function.is_some();
    let converted = match function {
        Some(source) => Ok(Some(source)),
        None => super::value::v8_value_to_json_with_limit(scope, value, max_bytes),
    };
    let serialized = match converted {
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
    let (presentation, required) = if is_function {
        (Some(stored_functions::record()), true)
    } else {
        super::output_projection::capture_stored_presentation(scope, value).unwrap_or_default()
    };
    if required && presentation.is_none() {
        reject_value_limit(scope, REQUIRED_EVIDENCE_TOO_LARGE);
        return;
    }
    if scope.is_execution_terminating() {
        return;
    }
    let limit_error = scope.get_slot_mut::<RuntimeState>().and_then(|state| {
        let plain = StoredValue::from_json(&key, &serialized);
        let mut stored = plain.clone().with_presentation(&serialized, presentation);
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
                let compact = plain.clone().with_presentation(
                    &serialized,
                    Some(serde_json::Value::Array(records)),
                );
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
            "Session storage has {MAX_SESSION_STORED_VALUES} entries; a new key cannot fit. {STORAGE_LIMIT_ADVICE}"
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
        "{} {cause} Usage: {usage}. {STAGED_WRITES_ADVICE}",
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
    if let Some(source) = value.function_source() {
        match stored_functions::compile(scope, &key, &source) {
            Some(function) => retval.set(function),
            None if scope.is_execution_terminating() => {}
            None => throw_type_error(scope, "failed to load stored function"),
        }
        return;
    }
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
