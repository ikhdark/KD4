//! Fits a read_file result into the model's delivery budget.

use serde_json::json;

use crate::tools::context::ToolInvocation;

use codex_tools::JsonToolOutput;

pub(super) fn compact_file_diagnostics(value: &mut serde_json::Value, invocation: &ToolInvocation) {
    if let Some(errors) = value.get_mut("selector_errors").and_then(serde_json::Value::as_array_mut) {
        for error in errors {
            let candidates = error["candidates"].as_array().map_or(0, Vec::len);
            if let Some(count) = error["omitted_candidates"].as_u64() {
                error["omitted_candidates"] = json!(count + candidates as u64);
            }
            error["candidates"] = json!([]);
            if let Some(message) = error["message"].as_str() {
                let end = message.floor_char_boundary(message.len().min(160));
                let bounded = format!("{}{}", &message[..end], if end < message.len() { "…" } else { "" });
                error["message"] = json!(bounded);
            }
        }
    }
    value["delivery_note"] = json!("Selector diagnostics were bounded for exact delivery. omitted_candidates and *_omitted count details not delivered; retry a smaller original-selector batch for complete diagnostics.");
    if let Some(fields) = value.as_object_mut() {
        fields.remove("page_selectors");
    }
    let mut fits = file_projection_fits(value, invocation);
    for (field, count) in [("selector_bindings", "selector_bindings_omitted"), ("selector_errors", "selector_errors_omitted")] {
        while !fits {
            let Some(rows) = value.get_mut(field).and_then(serde_json::Value::as_array_mut) else {
                break;
            };
            let old_len = rows.len();
            if old_len == 0 {
                break;
            }
            rows.truncate(old_len / 2);
            value[count] = json!(value[count].as_u64().unwrap_or(0) + (old_len - old_len / 2) as u64);
            fits = file_projection_fits(value, invocation);
        }
    }
}

// Reuse the recovery engine's lexical boundaries only when explicitly requested.
// Ordinary source reads do not parse JSON or build a new index. Exact source bytes
// (including whitespace and key order) remain the snapshot identity.
pub(super) fn file_projection_fits(value: &serde_json::Value, invocation: &ToolInvocation) -> bool {
    let output = JsonToolOutput::with_success(value.clone(), None);
    crate::tools::context::ensure_exact_model_delivery(&output, invocation).is_ok()
}
