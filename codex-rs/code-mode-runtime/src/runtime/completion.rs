//! Decide when JavaScript has settled and report the result to the actor.
//! Sending writes does not commit them: the session still checks cancellation,
//! snapshot conflicts and storage limits.

use std::collections::HashMap;
use std::sync::Arc;

use codex_code_mode_protocol::FunctionCallOutputContentItem;
use codex_code_mode_protocol::UNHANDLED_REJECTION;
use serde_json::Value as JsonValue;
use tokio::sync::mpsc;

use super::ERROR_TRUNCATION_SUFFIX;
use super::MAX_ERROR_TEXT_BYTES;
use super::MAX_SESSION_STORED_VALUES;
use super::MAX_SESSION_STORED_VALUE_BYTES;
use super::RuntimeEvent;
use super::RuntimeState;
use super::StoredValue;
use super::heap_guard::HEAP_LIMIT_EXCEEDED;
use super::heap_guard::heap_limit_exceeded;
use super::receipt_status::BatchStatus;
use super::value;
use super::value::value_to_error_text;

const CHECK_STORED_KEYS: &str = "Check listKeys() before reusing stored data.";

pub(super) extern "C" fn promise_rejected(message: v8::PromiseRejectMessage) {
    v8::callback_scope!(unsafe scope, &message);
    let promise = v8::Global::new(scope, message.get_promise());
    let Some(state) = scope.get_slot_mut::<RuntimeState>() else {
        return;
    };
    match message.get_event() {
        v8::PromiseRejectEvent::PromiseRejectWithNoHandler => {
            if state.unhandled_rejections.len() < super::MAX_OUTSTANDING_CALLBACKS_PER_CELL {
                state.unhandled_rejections.push(promise);
            } else {
                state.untracked_rejections += 1;
            }
        }
        v8::PromiseRejectEvent::PromiseHandlerAddedAfterReject => {
            if let Some(index) = state
                .unhandled_rejections
                .iter()
                .position(|pending| pending == &promise)
            {
                state.unhandled_rejections.swap_remove(index);
            } else {
                // V8 emits this event once, only for a rejected promise that
                // previously had no handler. Keep handles bounded while still
                // accounting for handled promises outside the retained prefix.
                state.untracked_rejections = state.untracked_rejections.saturating_sub(1);
            }
        }
        _ => {}
    }
}

/// At a microtask checkpoint, unhandled rejections fail the cell. Remaining tool
/// calls are reported as unawaited work and cancelled by the host before terminal
/// delivery.
/// A true result means the terminal event has been sent; stop pumping the isolate.
pub(super) fn finish_if_settled(
    scope: &mut v8::PinScope<'_, '_>,
    event_tx: &mpsc::UnboundedSender<RuntimeEvent>,
    pending_promise: Option<&v8::Global<v8::Promise>>,
) -> bool {
    if heap_limit_exceeded(scope) {
        // The termination dropped the queued continuations, so a pending
        // promise can no longer settle. send_result names the cause.
        send_scope_result(scope, event_tx, None);
        return true;
    }
    let unhandled = scope.get_slot::<RuntimeState>().and_then(|state| {
        state
            .unhandled_rejections
            .iter()
            .find(|promise| Some(*promise) != pending_promise)
            .cloned()
    });
    let async_error = if let Some(unhandled) = unhandled {
        let promise = v8::Local::new(scope, &unhandled);
        let reason = promise.result(scope);
        Some(format!(
            "{UNHANDLED_REJECTION}{}",
            value_to_error_text(scope, reason)
        ))
    } else if scope
        .get_slot::<RuntimeState>()
        .is_some_and(|state| state.untracked_rejections != 0)
    {
        Some("code mode cell exceeded its unhandled promise rejection tracking limit".to_string())
    } else {
        None
    };
    let error_text = if async_error.is_some() {
        async_error
    } else if let Some(pending_promise) = pending_promise {
        let promise = v8::Local::new(scope, pending_promise);
        match promise.state() {
            v8::PromiseState::Pending => {
                // Called only after a microtask checkpoint. Without a tool
                // call there is no producer that can wake JS.
                if scope.get_slot::<RuntimeState>().is_some_and(|state| !state.pending_tool_calls.is_empty()) {
                    return false;
                }
                Some("unresolved top-level promise: no pending tool call can resolve it".to_string())
            }
            v8::PromiseState::Fulfilled => None,
            v8::PromiseState::Rejected => {
                let result = promise.result(scope);
                Some(value_to_error_text(scope, result))
            }
        }
    } else {
        None
    };
    send_scope_result(scope, event_tx, error_text);
    true
}

pub(super) fn send_scope_result(
    scope: &mut v8::PinScope<'_, '_>,
    event_tx: &mpsc::UnboundedSender<RuntimeEvent>,
    error_text: Option<String>,
) {
    let stored_value_writes = scope
        .get_slot_mut::<RuntimeState>()
        .map(RuntimeState::stored_value_completion)
        .unwrap_or_default();

    send_result(scope, event_tx, stored_value_writes, error_text);
}

fn unawaited_tool_error(scope: &v8::PinScope<'_, '_>) -> Option<String> {
    scope.get_slot::<RuntimeState>().and_then(|state| {
        (!state.pending_tool_calls.is_empty()).then(|| {
            format!(
                "cell completed with {} unawaited tool call(s); outstanding tool work is cancelled",
                state.pending_tool_calls.len()
            )
        })
    })
}

const EDIT_DRAFT_PREFIX: &str = "edit_source:";
const SCRIPT_EXCEPTION: &str = "Script exception: ";
/// A new draft retires the oldest one, so the model never has to clean up.
const MAX_EDIT_DRAFTS: usize = 4;
const EDIT_DRAFT_KEPT: &str = "This cell's text is kept for the next cell:";

fn helper_evidence(text: &str) -> (String, String) {
    let prefix = format!("Code mode helper evidence {}\n", uuid::Uuid::new_v4());
    let evidence = format!("{prefix}{text}");
    (prefix, evidence)
}

fn diagnostic_prefix(text: &str, limit: usize) -> &str {
    &text[..text.floor_char_boundary(limit)]
}

// Drop the oversized backing buffer.
fn clip_runtime_error(text: &str) -> String {
    let mut bounded = String::with_capacity(MAX_ERROR_TEXT_BYTES);
    bounded.push_str(diagnostic_prefix(text, MAX_ERROR_TEXT_BYTES - ERROR_TRUNCATION_SUFFIX.len()));
    bounded.push_str(ERROR_TRUNCATION_SUFFIX);
    bounded
}

pub(super) fn send_result(
    scope: &v8::PinScope<'_, '_>,
    event_tx: &mpsc::UnboundedSender<RuntimeEvent>,
    mut stored_value_writes: HashMap<String, StoredValue>,
    error_text: Option<String>,
) {
    // Whatever text the termination left behind describes only its symptom.
    let error_text = if heap_limit_exceeded(scope) {
        Some(HEAP_LIMIT_EXCEEDED.to_string())
    } else {
        error_text
    };
    // Tool calls are cancelled by the owner at completion. Every terminal path
    // reports abandoned ones as a failure, without replacing an earlier error.
    let error_text = error_text.or_else(|| unawaited_tool_error(scope));
    // Catching an admission error and completing successfully can compact and
    // commit retained evidence. A failed quota-exceeding cell is transactional:
    // do not commit the prefix of its writes.
    let rollback = error_text.is_some()
        && scope.get_slot::<RuntimeState>().is_some_and(|state| state.storage_limit_rejected);
    if rollback {
        stored_value_writes.clear();
    }
    // Preserve the normal store transaction, including concurrent read checks,
    // cancellation and quota rejection. Never replay code or replace a user key.
    let mut error_text = error_text;
    // Optional loads still return undefined. Only identify literal misses on
    // the error path, without listing stored values or guessing a replacement.
    if let Some(error) = error_text.as_mut()
        && error.starts_with("TypeError: Cannot read properties of undefined")
        && !error.contains(value::HELPER_MARKER)
        && let Some(state) = scope.get_slot::<RuntimeState>()
        && let (Some(reads), Some(source)) = (&state.stored_value_reads, &state.edit_source)
    {
        let mut missing = reads.iter().filter(|key| {
            !state.stored_values.contains_key(*key)
                && !stored_value_writes.contains_key(*key)
                && key.len() <= 128
                && key.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.:".contains(&b))
                && (source.contains(&format!("load(\"{key}\")"))
                    || source.contains(&format!("load('{key}')")))
        });
        if let Some(key) = missing.next() && missing.next().is_none() {
            error.push_str(&format!(
                "\nload({key:?}) returned undefined. {CHECK_STORED_KEYS}"
            ));
        }
    }
    // Name the field that was missing, unless a missing stored key already explains it.
    if let Some(error) = error_text.as_mut()
        && !error.contains(value::HELPER_MARKER)
        && !error.contains(CHECK_STORED_KEYS)
        && let Some(state) = scope.get_slot::<RuntimeState>()
        && let Some(hint) = super::result_shapes::explain(state, error.strip_prefix(UNHANDLED_REJECTION).unwrap_or(error))
    {
        error.push_str(&hint);
    }
    if let Some(error) = error_text.as_mut()
        && !error.contains(value::HELPER_MARKER)
        && let Some(state) = scope.get_slot::<RuntimeState>()
        && state.next_tool_call_id == 1
        && !state.storage_limit_rejected
        && stored_value_writes.len() < super::MAX_STORED_WRITES
        && let Some(source) = &state.edit_source
        // A previously stored builder can fail inside its own anchor check.
        // The caller's source need not name a patch or storage operation.
        && (state.stored_value_reads.as_ref().is_none_or(|reads| !reads.is_empty())
            || ["apply_patch", "replace", "store("].iter().any(|marker| source.contains(*marker)))
    {
        let key = format!("{EDIT_DRAFT_PREFIX}{}", uuid::Uuid::now_v7());
        if !state.stored_values.contains_key(&key) && !stored_value_writes.contains_key(&key) {
            let draft = StoredValue::new(&key, JsonValue::String(source.clone()));
            // The key carries its time, so the first one is the oldest draft.
            let mut drafts = state.stored_values.keys().filter(|key| {
                key.strip_prefix(EDIT_DRAFT_PREFIX).is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
            }).collect::<Vec<_>>();
            drafts.sort_unstable();
            let retired = drafts.len().saturating_sub(MAX_EDIT_DRAFTS - 1);
            let retired = &drafts[..retired];
            let retired_bytes = retired.iter().map(|key| state.stored_values[*key].bytes).sum::<usize>();
            if state.stored_values.len() - retired.len() < MAX_SESSION_STORED_VALUES
                && (state.total_stored_value_bytes - retired_bytes).saturating_add(draft.bytes)
                    <= MAX_SESSION_STORED_VALUE_BYTES
                && stored_value_writes.len() + retired.len() < super::MAX_STORED_WRITES
            {
                for key in retired {
                    stored_value_writes.insert((*key).clone(), StoredValue::deletion(key));
                }
                stored_value_writes.insert(key.clone(), draft);
                error.push_str(&format!("\n{EDIT_DRAFT_KEPT} load({key:?})"));
            }
        }
    }
    if !stored_value_writes.is_empty() {
        let reads = scope
            .get_slot::<RuntimeState>()
            .and_then(|state| state.stored_value_reads.clone())
            .map(Arc::new);
        for stored in stored_value_writes.values_mut() {
            stored.read_dependencies = reads.clone();
        }
    }
    let error_text = error_text.map(|text| {
        if let Some((diagnostic, graph)) = text.split_once(value::RESULTS_HEADER)
            && let Some(state) = scope.get_slot::<RuntimeState>()
        {
            let (evidence_prefix, evidence_text) = helper_evidence(&text);
            let evidence_bytes = evidence_text.len();
            // The full item uses the normal bounded output owner. The core
            // hides it only after matching this host envelope and exact size;
            // admission loss remains explicit and never authorizes replay.
            state.emit_output(FunctionCallOutputContentItem::InputText { text: evidence_text });
            let nodes = graph
                .starts_with("{\n")
                .then(|| value::decode_helper_graph(graph))
                .flatten();
            let nodes = nodes.as_ref().and_then(JsonValue::as_object);
            let first_node_line = diagnostic.bytes().filter(|byte| *byte == b'\n').count() + 5;
            let mut summaries = Vec::new();
            let mut summary_bytes = 2;
            let evidence_complete = |node: &JsonValue| {
                node.get("_codex_evidence").is_none_or(|metadata| metadata["complete"] != false)
            };
            for (index, (id, node)) in nodes.into_iter().flat_map(|nodes| nodes.iter()).enumerate() {
                let summary = serde_json::json!({
                    "node_id": id,
                    "status": node.get("status").and_then(BatchStatus::from_value),
                    "input_index": node.get("input_index").and_then(JsonValue::as_u64),
                    "evidence_line": first_node_line + index,
                    "evidence_complete": evidence_complete(node),
                });
                summary_bytes += summary.to_string().len() + 1;
                if summaries.len() >= 16 || summary_bytes > 4096 { break; }
                summaries.push(summary);
            }
            let omitted_node_summaries = nodes.map_or(0, |nodes| nodes.len().saturating_sub(summaries.len()));
            return serde_json::json!({
                "kind": "code_mode_helper_failure", "version": 1,
                "diagnostic": diagnostic_prefix(diagnostic, 1024),
                "evidence_prefix": evidence_prefix, "evidence_bytes": evidence_bytes,
                "node_count": nodes.map(serde_json::Map::len),
                "omitted_node_summaries": omitted_node_summaries,
                "nodes": summaries,
                "evidence_complete": nodes.is_some_and(|nodes| nodes.values().all(evidence_complete)),
                "retry_safe": false,
            }).to_string();
        }
        if let Some((diagnostic, _)) = text.split_once(value::EVIDENCE_HEADER)
            && text.len() > 1024
            && let Some(state) = scope.get_slot::<RuntimeState>()
        {
            let (prefix, evidence_text) = helper_evidence(&text);
            let bytes = evidence_text.len();
            if state.try_emit_output(FunctionCallOutputContentItem::InputText { text: evidence_text }) {
                return serde_json::json!({
                    "kind":"code_mode_helper_failure", "version":1, "attachment":"evidence",
                    "diagnostic":diagnostic_prefix(diagnostic, 640), "evidence_prefix":prefix,
                    "evidence_bytes":bytes, "retry_safe":false,
                }).to_string();
            }
            return clip_runtime_error(&text);
        }
        if text.len() > MAX_ERROR_TEXT_BYTES {
            // Error frames stay small, but settled helper evidence belongs
            // in the existing bounded content/artifact path before clipping.
            if text.contains(value::HELPER_MARKER)
                && let Some(state) = scope.get_slot::<RuntimeState>()
            {
                state.emit_output(FunctionCallOutputContentItem::InputText { text: text.clone() });
            }
            return clip_runtime_error(&text);
        }
        // Never promote a thrown value (including a custom stack) to a runtime receipt.
        if text.trim_start().starts_with('{')
            && let Ok(value) = serde_json::from_str::<JsonValue>(&text)
            && matches!(value["kind"].as_str(), Some("code_mode_store_commit_failure" | "code_mode_helper_failure"))
        {
            return format!("{SCRIPT_EXCEPTION}{text}");
        }
        text
    });
    let error_text = error_text.map(|error| {
        if rollback { crate::session_runtime::quota_rejection(&error) } else { error }
    });
    let _ = event_tx.send(RuntimeEvent::Result {
        stored_value_writes,
        output_loss: scope
            .get_slot::<RuntimeState>()
            .and_then(|state| state.output_admission.output_loss()),
        error_text,
    });
}
