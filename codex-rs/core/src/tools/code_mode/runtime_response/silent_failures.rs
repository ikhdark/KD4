//! Owns the notice about a failed call whose failure the script got as an ordinary value and did
//! not print.

use codex_code_mode::RuntimeResponse;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_tools::ToolName;
use codex_utils_string::truncate_middle_chars;
use serde_json::Value as JsonValue;

use crate::tools::code_mode::packet::CodeModePacketReceipt;

const NOT_PRINTED: &str = "This call failed and the script did not print the reason.";
const MAX_LISTED_FAILURES: usize = 4;
const MAX_REASON_BYTES: usize = 800;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::tools::code_mode) struct ReturnedFailure {
    call_id: String,
    tool_name: String,
    reason: String,
}

impl ReturnedFailure {
    pub(in crate::tools::code_mode) fn new(call_id: &str, tool_name: &ToolName, result: &JsonValue) -> Self {
        let reason = ["/text", "/output", "/tool_failure/message"].into_iter()
            .find_map(|field| result.pointer(field)?.as_str().filter(|reason| !reason.is_empty()))
            .map_or_else(|| result.to_string(), str::to_owned);
        Self { call_id: call_id.to_owned(), tool_name: tool_name.to_string(), reason }
    }

    fn is_told_by(&self, text: &str) -> bool {
        let in_json = serde_json::Value::from(self.reason.as_str()).to_string();
        text.contains(&self.call_id)
            || text.contains(&self.reason)
            || text.contains(&in_json[1..in_json.len() - 1])
    }
}

/// Without this a cell looks successful although one of its calls was not.
pub(super) fn push_silent_failures(
    packet: &mut CodeModePacketReceipt,
    response: &RuntimeResponse,
    post_tool_use_feedback: &mut Vec<FunctionCallOutputContentItem>,
) {
    use codex_code_mode::FunctionCallOutputContentItem as ScriptItem;

    let mut failures = std::mem::take(&mut packet.returned_failures);
    if failures.is_empty() {
        return;
    }
    let printed = response.script_items().filter_map(|item| match item {
        ScriptItem::InputText { text } | ScriptItem::AttributedText { text, .. } => Some(text.as_str()),
        ScriptItem::InputImage { .. } => None,
    });
    let pending_notices = packet.unobserved_settlements.iter().filter_map(|item| match item {
        FunctionCallOutputContentItem::InputText { text } => Some(text.as_str()),
        _ => None,
    });
    for text in printed.chain(pending_notices) {
        failures.retain(|failure| !failure.is_told_by(text));
    }
    for failure in failures.iter().take(MAX_LISTED_FAILURES) {
        post_tool_use_feedback.push(FunctionCallOutputContentItem::InputText {
            text: serde_json::json!({"nested_call_failure": {
                "call_id": failure.call_id,
                "tool_name": failure.tool_name,
                "reason": truncate_middle_chars(&failure.reason, MAX_REASON_BYTES),
                "notice": NOT_PRINTED,
            }})
            .to_string(),
        });
    }
    if let Some(omitted) = failures.len().checked_sub(MAX_LISTED_FAILURES).filter(|omitted| *omitted > 0) {
        post_tool_use_feedback.push(FunctionCallOutputContentItem::InputText {
            text: serde_json::json!({"omitted_nested_call_failures": omitted}).to_string(),
        });
    }
}
