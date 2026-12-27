//! Owns the text of a JavaScript error with its helper evidence.

use serde_json::Value as JsonValue;

use super::EXECUTION_TERMINATED_MESSAGE;
use super::bounded_string;
use super::copy_string;
use super::json::has_reserved_json_object_key;

const PYTHON_INDEX_HINT: &str =
    "\nHint: JavaScript strings use .indexOf(value), not Python's .index(value); a missing match returns -1.";
const EVIDENCE_UNAVAILABLE: &str =
    "[evidence unavailable: unserializable or exceeds remaining 16 MiB error-evidence budget]";

// Retained helper evidence is independent of display conversion limits. The
// existing encoded-output admission still bounds its content/IPC publication.
const MAX_HELPER_EVIDENCE_BYTES: usize = 16 * 1024 * 1024;

// Completion recognizes these same headers when it moves an attachment to
// canonical output. Other helper fields still suppress draft-source recovery.
pub(in crate::runtime) const HELPER_MARKER: &str = "\nHelper ";

pub(in crate::runtime) const RESULTS_HEADER: &str = "\nHelper results:\n";

pub(in crate::runtime) use codex_code_mode_protocol::HELPER_EVIDENCE_HEADER as EVIDENCE_HEADER;

pub(in crate::runtime) fn decode_helper_graph(json: &str) -> Option<JsonValue> {
    // The caller may supply the start of a larger diagnostic, so qualify the
    // first JSON value before parsing any object into serde_json::Value.
    let raw = serde_json::Deserializer::from_str(json)
        .into_iter::<&serde_json::value::RawValue>()
        .next()?
        .ok()?;
    (!has_reserved_json_object_key(raw.get()))
        .then(|| serde_json::from_str(raw.get()).ok())
        .flatten()
}

fn diagnostic_string(scope: &mut v8::PinScope<'_, '_>, value: v8::Local<'_, v8::String>) -> String {
    let limit = super::super::MAX_ERROR_TEXT_BYTES;
    if value.utf8_length(scope) <= limit {
        return copy_string(scope, value);
    }
    let mut bytes = vec![0; limit - super::super::ERROR_TRUNCATION_SUFFIX.len()];
    let written = value.write_utf8_v2(scope, &mut bytes, v8::WriteFlags::kReplaceInvalidUtf8, None);
    bytes.truncate(written);
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    text.push_str(super::super::ERROR_TRUNCATION_SUFFIX);
    text
}

pub(in crate::runtime) fn value_to_error_text(
    scope: &mut v8::PinScope<'_, '_>,
    value: v8::Local<'_, v8::Value>,
) -> String {
    if scope.is_execution_terminating() {
        return EXECUTION_TERMINATED_MESSAGE.to_string();
    }
    // Captured before the TryCatch borrows the scope. Used only to repair a
    // call to a nested tool name that this cell's catalog does not contain.
    let enabled_tools = scope
        .get_slot::<super::super::RuntimeState>()
        .map(|state| std::sync::Arc::clone(&state.enabled_tools));
    let tc = std::pin::pin!(v8::TryCatch::new(scope));
    let mut tc = tc.init();
    let object = v8::Local::<v8::Object>::try_from(value).ok();
    let stack = object.and_then(|object| {
        let key = v8::String::new(&tc, "stack")?;
        v8::Local::<v8::String>::try_from(object.get(&tc, key.into())?).ok()
    });
    if tc.is_execution_terminating() {
        return EXECUTION_TERMINATED_MESSAGE.to_string();
    }
    tc.reset();
    let string = stack.or_else(|| value.to_string(&tc));
    if tc.is_execution_terminating() {
        return EXECUTION_TERMINATED_MESSAGE.to_string();
    }
    tc.reset();
    let mut text = string
        .map(|string| diagnostic_string(&mut tc, string))
        .unwrap_or_else(|| "[unprintable exception]".to_string());
    if let Some(projected) = codex_code_mode_protocol::model_visible_error_text(&text) {
        text = projected;
    }
    if text.lines().next().is_some_and(|line| {
        line.starts_with("TypeError: ") && line.ends_with(".index is not a function")
    }) {
        text.push_str(PYTHON_INDEX_HINT);
    }
    // A guessed tool name is the most common invalid nested call. Name the
    // catalog's candidates instead of returning a bare TypeError.
    let missing_tool = text
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("TypeError: tools."))
        .and_then(|rest| rest.strip_suffix(" is not a function"))
        .filter(|name| !name.is_empty() && !name.contains(char::is_whitespace))
        .map(str::to_owned);
    if let Some(name) = missing_tool
        && let Some(catalog) = enabled_tools.as_deref()
        && catalog.resolve_requested_name(&name).is_none()
    {
        let diagnostic = catalog.resolution_diagnostic(Some(name.as_str()));
        text.push_str(&format!(
            "\nHint: no nested tool named `{name}` is enabled in this cell; it did not run. Resolution: {diagnostic}"
        ));
    }
    // Uncaught helper failures must carry their settled receipts through the
    // existing canonical cell-output artifact, not just the small nested-call
    // fallback. Do not run this on successful results or emit extra tool calls.
    // A run_graph capability preflight carries its missing names instead.
    if let Some(object) = object {
        for (field, header) in [
            ("results", RESULTS_HEADER),
            ("evidence", EVIDENCE_HEADER),
            ("missing_capabilities", "\nHelper missing_capabilities:\n"),
            ("omitted_capabilities", "\nHelper omitted_capabilities:\n"),
        ] {
            let Some(key) = v8::String::new(&tc, field) else {
                continue;
            };
            let attached = object.get(&tc, key.into());
            if tc.is_execution_terminating() {
                return EXECUTION_TERMINATED_MESSAGE.to_string();
            }
            tc.reset();
            let Some(attached) = attached.filter(|value| !value.is_undefined()) else {
                continue;
            };
            let remaining = MAX_HELPER_EVIDENCE_BYTES.saturating_sub(text.len() + field.len() + 32);
            let mut serialized = if field == "results" {
                // Graph receipts are canonical evidence, not a tool-display
                // projection. One JSON node per line allows selective recovery
                // through the existing cell-output artifact without replay.
                super::super::output_projection::bounded_graph_json_codec(&mut tc, attached, remaining)
                    .and_then(|value| v8::Local::<v8::String>::try_from(value).ok())
                    .and_then(|json| bounded_string(&mut tc, json, remaining).ok())
                    .and_then(|json| {
                        let value = decode_helper_graph(&json)?;
                        let nodes = value.as_object()?;
                        let rows = nodes.iter().map(|(id, node)| {
                            format!("{}:{}", serde_json::to_string(id).unwrap_or_default(), node)
                        }).collect::<Vec<_>>();
                        let indexed = format!("{{\n{}\n}}", rows.join(",\n"));
                        // Framing must not exceed the existing error-evidence
                        // cap. Keep exact compact JSON at that rare boundary.
                        Some(if indexed.len() <= remaining { indexed } else { json })
                    })
            } else {
                super::super::output_projection::stringify_with_limit(&mut tc, attached, remaining)
                    .ok()
                    .flatten()
                    .and_then(|json| bounded_string(&mut tc, json, remaining).ok())
            };
            if tc.is_execution_terminating() {
                return EXECUTION_TERMINATED_MESSAGE.to_string();
            }
            tc.reset();
            if serialized.is_none() {
                serialized = super::super::output_projection::bounded_helper_evidence_json_codec(
                    &mut tc, attached, remaining,
                )
                .and_then(|value| v8::Local::<v8::String>::try_from(value).ok())
                .and_then(|json| bounded_string(&mut tc, json, remaining).ok());
                if tc.is_execution_terminating() {
                    return EXECUTION_TERMINATED_MESSAGE.to_string();
                }
                tc.reset();
            }
            text.push_str(header);
            text.push_str(serialized.as_deref().unwrap_or(
                EVIDENCE_UNAVAILABLE,
            ));
        }
    }
    text
}

pub(in crate::runtime) fn throw_type_error(scope: &mut v8::PinScope<'_, '_>, message: &str) {
    // Allocating/throwing a catchable exception must not replace termination.
    if scope.is_execution_terminating() {
        return;
    }
    if let Some(message) = v8::String::new(scope, message) {
        let error = v8::Exception::type_error(scope, message);
        scope.throw_exception(error);
    }
}

pub(in crate::runtime) fn error_value<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    message: &str,
) -> v8::Local<'s, v8::Value> {
    if scope.is_execution_terminating() {
        return v8::undefined(scope).into();
    }
    let Some(error_message) = v8::String::new(scope, message) else {
        return v8::undefined(scope).into();
    };
    let error = v8::Exception::error(scope, error_message);
    // The bridge keeps its existing string transport, but a native failure
    // envelope remains machine-readable on caught JavaScript exceptions.
    if let Ok(envelope) = serde_json::from_str::<JsonValue>(message)
        && let Some(failure) = envelope.get("tool_failure")
        && serde_json::from_value::<codex_protocol::tool_failure::ToolFailure>(failure.clone()).is_ok()
        && let Ok(object) = v8::Local::<v8::Object>::try_from(error)
        && let Some(json) = v8::String::new(scope, &failure.to_string())
        && let Some(value) = v8::json::parse(scope, json)
        && let Some(key) = v8::String::new(scope, "tool_failure")
    {
        if object.create_data_property(scope, key.into(), value) == Some(true) {
            if message.len() <= 4096
                && envelope.as_object().is_some_and(|fields| fields.len() == 1)
                && serde_json::to_string(&envelope).is_ok_and(|json| json == message)
            {
                super::super::output_projection::register_native_failure_message(scope, error, error_message);
            }
        } else if !scope.is_execution_terminating() {
            // The original textual envelope is retained even on allocation failure.
            tracing::warn!(target: super::LOG_TARGET, "failed to attach typed tool failure to native error");
        }
    }
    error
}
