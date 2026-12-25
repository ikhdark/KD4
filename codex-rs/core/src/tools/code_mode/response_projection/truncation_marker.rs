//! Owns the marker that tells the registry which output a cell omitted.

use serde_json::Value as JsonValue;

use crate::tools::context::FunctionToolOutput;
use super::budget::omitted_line_selector;
use super::super::VISIBLE_OUTPUT_TRUNCATED_KEY;

pub(super) fn mark_truncation(
    helper_recovery_selector: Option<JsonValue>,
    canonical_text_only: bool,
    packet_token_limit: usize,
    visible_output_truncated: bool,
    omitted_lines: Vec<(usize, usize)>,
    output: &mut FunctionToolOutput,
) {
    if visible_output_truncated || helper_recovery_selector.is_some() {
        output.essential_inline.insert(
            "cell_output_packet_token_limit".into(),
            packet_token_limit.into(),
        );
        output.essential_inline.insert(
            VISIBLE_OUTPUT_TRUNCATED_KEY.to_string(),
            JsonValue::Bool(true),
        );
        let mut omitted_lines = omitted_lines;
        let recovery_selector = match (omitted_lines.is_empty(), helper_recovery_selector) {
            // Ordinary line coordinates address joined text only. The root
            // selector works for mixed output without treating byte ranges as
            // lines or retrieving the wrong text item.
            (_, _) if visible_output_truncated && !canonical_text_only =>
                Some(serde_json::json!({"kind":"json_pointer", "pointer":""})),
            (false, Some(helper)) if helper["kind"] == "lines" => {
                if let (Some(start), Some(end)) = (helper["start"].as_u64(), helper["end"].as_u64()) {
                    omitted_lines.push((start as usize, end as usize));
                }
                omitted_line_selector(omitted_lines)
            }
            (false, Some(_)) => Some(serde_json::json!({"kind":"json_pointer", "pointer":""})),
            (true, helper) => helper,
            (false, None) => omitted_line_selector(omitted_lines),
        };
        if let Some(selector) = recovery_selector {
            output.essential_inline.insert(
                "cell_output_recovery_selector".into(),
                selector,
            );
        }
    }
}
