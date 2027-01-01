//! Owns presenting the failure envelope written by a JavaScript helper.

use codex_protocol::models::FunctionCallOutputContentItem;
use serde_json::Value as JsonValue;
use super::code_mode_text_content;

pub(in crate::tools::code_mode) fn helper_failure_receipt(error: &str) -> Option<JsonValue> {
    let mut receipt = serde_json::from_str::<JsonValue>(error).ok()?;
    // A failed named-state transaction can wrap the script's original helper.
    if super::store_commit::is_store_commit_failure(&receipt) {
        receipt = serde_json::from_str(receipt["script_error"].as_str()?).ok()?;
    }
    (receipt["kind"] == "code_mode_helper_failure" && receipt["version"] == 1).then_some(receipt)
}

pub(in crate::tools::code_mode) fn matches_helper_evidence(receipt: &JsonValue, text: &str) -> bool {
    receipt["evidence_bytes"].as_u64() == Some(text.len() as u64)
        && receipt["evidence_prefix"].as_str().is_some_and(|prefix| text.starts_with(prefix))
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
        let index = content_items.iter().rposition(|item| matches!(item,
            FunctionCallOutputContentItem::InputText { text }
                if matches_helper_evidence(receipt, text)))?;
        receipt.as_object_mut()?.remove("evidence_prefix");
        if index < attribution.len() {
            attribution.remove(index);
        }
        Some(content_items.remove(index))
    });
    if let Some(receipt) = &mut helper_failure {
        *script_error = Some(receipt["diagnostic"].as_str().unwrap_or("dependency graph failed").to_owned());
        receipt["evidence_output_available"] = JsonValue::Bool(helper_evidence.is_some());
        if receipt["attachment"] != "evidence" {
            receipt["notice"] = HELPER_NODES.into();
        }
    }
    (helper_failure, helper_evidence)
}

const HELPER_NODES: &str = "All started nodes settled.";
/// More evidence than this stays in the saved output, with the rows of the failed nodes shown.
const SHOWN_EVIDENCE_TOKENS: usize = 3_000;
const SHOWN_FAILED_NODES: usize = 3;
const SHOWN_NODE_BYTES: usize = 1_500;

/// Evidence that fits beside the cell's own output is ordinary output: it needs neither a
/// summary nor a selector.
pub(super) fn show_fitting_evidence(
    content_items: &mut Vec<FunctionCallOutputContentItem>,
    attribution: &mut Vec<Option<codex_code_mode::OutputAttribution>>,
    helper_failure: Option<JsonValue>,
    helper_evidence: Option<FunctionCallOutputContentItem>,
    script_error: Option<&str>,
    packet_tokens: usize,
) -> (Option<JsonValue>, Option<FunctionCallOutputContentItem>) {
    let Some(FunctionCallOutputContentItem::InputText { text }) = &helper_evidence else {
        return (helper_failure, helper_evidence);
    };
    let count = codex_utils_output_truncation::model_token_count_capped;
    let evidence = count(text, SHOWN_EVIDENCE_TOKENS);
    // Half of the packet stays for the diagnostic, the nested results and the live handles.
    let room = (packet_tokens / 2).saturating_sub(evidence);
    if evidence > SHOWN_EVIDENCE_TOKENS || room == 0 || count(&code_mode_text_content(content_items), room) > room {
        return (helper_failure, helper_evidence);
    }
    if attribution.len() == content_items.len() {
        attribution.push(None);
    }
    // The evidence starts with the error, which stands above it already.
    let repeated = text.split_once('\n').and_then(|(_, text)| text.split_once(codex_code_mode::HELPER_EVIDENCE_HEADER))
        .filter(|(error, _)| script_error == Some(*error)).map(|(_, evidence)| evidence.to_owned());
    content_items.extend(match repeated {
        Some(evidence) => Some(FunctionCallOutputContentItem::InputText {
            text: format!("{}{evidence}", codex_code_mode::HELPER_EVIDENCE_HEADER.trim_start()),
        }),
        None => helper_evidence,
    });
    (None, None)
}

/// The start of a failed node's row, which carries its error.
fn failed_node_row(node: &JsonValue, evidence: &str) -> Option<String> {
    let line = usize::try_from(node["evidence_line"].as_u64()?).ok()?.checked_sub(1)?;
    let row = evidence.lines().nth(line).filter(|_| node["status"] == "rejected")?;
    Some(row[..row.floor_char_boundary(SHOWN_NODE_BYTES)].to_owned())
}

pub(super) fn address_helper_evidence(
    output_loss: &Option<codex_code_mode::OutputLoss>,
    content_items: &mut [FunctionCallOutputContentItem],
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
                let mut shown = 0;
                for node in nodes {
                    if shown < SHOWN_FAILED_NODES && let Some(row) = failed_node_row(node, text) {
                        node["evidence_row"] = row.into();
                        shown += 1;
                    }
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
