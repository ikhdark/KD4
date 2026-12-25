//! Owns presenting the failure envelope written by a JavaScript helper.

use codex_protocol::models::FunctionCallOutputContentItem;
use serde_json::Value as JsonValue;

pub(in crate::tools::code_mode) fn helper_failure_receipt(error: &str) -> Option<JsonValue> {
    serde_json::from_str::<JsonValue>(error).ok()
        .filter(|receipt| receipt["kind"] == "code_mode_helper_failure" && receipt["version"] == 1)
}

pub(super) fn append_helper_summary(item: &mut FunctionCallOutputContentItem, receipt: &JsonValue) {
    if let FunctionCallOutputContentItem::InputText { text } = item {
        text.push_str(&format!("\nHelper summary:\n{receipt}"));
    }
}
