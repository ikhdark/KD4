//! Owns presenting the failure envelope written by a JavaScript helper.

use codex_protocol::models::FunctionCallOutputContentItem;
use serde_json::Value as JsonValue;
use super::code_mode_text_content;

pub(in crate::tools::code_mode) fn helper_failure_receipt(error: &str) -> Option<JsonValue> {
    serde_json::from_str::<JsonValue>(error).ok()
        .filter(|receipt| receipt["kind"] == "code_mode_helper_failure" && receipt["version"] == 1)
}

pub(super) fn append_helper_summary(item: &mut FunctionCallOutputContentItem, receipt: &JsonValue) {
    if let FunctionCallOutputContentItem::InputText { text } = item {
        text.push_str(&format!("\nHelper summary:\n{receipt}"));
    }
}

pub(super) fn extract_helper_evidence(
    content_items: &mut Vec<FunctionCallOutputContentItem>,
    attribution: &mut Vec<Option<codex_code_mode::OutputAttribution>>,
    script_error: &mut Option<String>,
) -> (Option<JsonValue>, Option<FunctionCallOutputContentItem>) {
    let mut helper_failure = script_error.as_deref().and_then(helper_failure_receipt);
    let helper_evidence = helper_failure.as_mut().and_then(|receipt| {
        let prefix = receipt["evidence_prefix"].as_str()?;
        let bytes = receipt["evidence_bytes"].as_u64()?;
        let index = content_items.iter().rposition(|item| matches!(item,
            FunctionCallOutputContentItem::InputText { text }
                if text.starts_with(prefix) && text.len() as u64 == bytes))?;
        receipt.as_object_mut()?.remove("evidence_prefix");
        if index < attribution.len() {
            attribution.remove(index);
        }
        Some(content_items.remove(index))
    });
    if let Some(receipt) = &mut helper_failure {
        *script_error = Some(receipt["diagnostic"].as_str().unwrap_or("dependency graph failed").to_owned());
        receipt["evidence_output_available"] = JsonValue::Bool(helper_evidence.is_some());
        receipt["notice"] = if receipt["attachment"] == "evidence" {
            "Recover the helper attachment from the canonical cell-output artifact. Verify committed endpoints; do not replay writes.".into()
        } else {
            "All started nodes settled; do not replay completed work. Recover only needed node selectors from the canonical cell-output artifact; unavailable evidence is not permission to rerun effects.".into()
        };
    }
    (helper_failure, helper_evidence)
}

pub(super) fn address_helper_evidence(
    output_loss: &Option<codex_code_mode::OutputLoss>,
    content_items: &mut Vec<FunctionCallOutputContentItem>,
    mut helper_failure: Option<JsonValue>,
    helper_evidence: Option<FunctionCallOutputContentItem>,
    diagnostic_index: Option<usize>,
    canonical_content_items: &mut Vec<FunctionCallOutputContentItem>,
    line_offset: usize,
) -> Option<JsonValue> {
    let mut helper_recovery_selector = None;
    if let Some(receipt) = &mut helper_failure {
        if let Some(FunctionCallOutputContentItem::InputText { text }) = &helper_evidence {
            let text_only = canonical_content_items.iter().all(|item|
                matches!(item, FunctionCallOutputContentItem::InputText { .. }));
            let start = text_only.then(|| {
                let prefix = code_mode_text_content(&*canonical_content_items);
                // The two summary newlines below precede this canonical-only item.
                line_offset + prefix.bytes().filter(|byte| *byte == b'\n').count()
                    + usize::from(!prefix.is_empty()) + 3
            });
            if let Some(nodes) = receipt["nodes"].as_array_mut() {
                for node in nodes {
                    if let (Some(start), Some(relative)) = (start, node["evidence_line"].as_u64()) {
                        let line = start + relative.saturating_sub(1) as usize;
                        node["selector"] = serde_json::json!({"kind":"lines", "start":line, "end":line});
                    }
                    if let Some(node) = node.as_object_mut() { node.remove("evidence_line"); }
                }
            }
            let selector = match start {
                Some(start) => serde_json::json!({"kind":"lines", "start":start,
                    "end":start + text.lines().count().saturating_sub(1)}),
                None => {
                    // Mixed-modality canonical output is a JSON item array,
                    // not line-oriented text. Address the exact helper item.
                    let index = canonical_content_items.len() + 1 + usize::from(output_loss.is_some());
                    serde_json::json!({"kind":"json_pointer", "pointer":format!("/{index}/text")})
                }
            };
            receipt["evidence_selector"] = selector.clone();
            helper_recovery_selector = Some(selector);
        }
        if let Some(index) = diagnostic_index {
            append_helper_summary(&mut canonical_content_items[index], receipt);
            // The same diagnostic was placed verbatim under "Script error".
            // Keep its structured copy in custody, not twice in the display.
            // Both summaries occupy one JSON line for the selectors above.
            if receipt["diagnostic"].is_string()
                && let Some(fields) = receipt.as_object_mut()
            {
                fields.shift_remove("diagnostic");
            }
            append_helper_summary(&mut content_items[index], receipt);
        }
    }
    canonical_content_items.extend(helper_evidence);
    helper_recovery_selector
}
