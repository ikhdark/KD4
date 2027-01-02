//! Owns the notice about what KD4 added to a plan result and the script did not print.

use codex_code_mode::RuntimeResponse;
use codex_protocol::models::FunctionCallOutputContentItem;
use serde_json::Map;
use serde_json::Value as JsonValue;

use crate::tools::code_mode::packet::CodeModePacketReceipt;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::tools::code_mode) struct PlanNotes(Map<String, JsonValue>);

impl PlanNotes {
    pub(in crate::tools::code_mode) fn of(result: &JsonValue) -> Option<Self> {
        Some(codex_code_mode::plan_notes(result)).filter(|notes| !notes.is_empty()).map(Self)
    }
}

fn is_told_by(note: &JsonValue, text: &str) -> bool {
    let json = note.to_string();
    // A script can print a text on its own or inside JSON.
    note.as_str().map_or_else(|| text.contains(&json), |note| {
        text.contains(note) || text.contains(&json[1..json.len() - 1])
    })
}

/// A script that prints other things leaves out a result that it expects to know: its own plan.
/// Without this nobody would read what KD4 added.
pub(super) fn push_plan_notes(
    packet: &mut CodeModePacketReceipt,
    response: &RuntimeResponse,
    post_tool_use_feedback: &mut Vec<FunctionCallOutputContentItem>,
) {
    for PlanNotes(mut notes) in std::mem::take(&mut packet.plan_notes) {
        notes.retain(|_, note| !super::printed_texts(response).any(|text| is_told_by(note, text)));
        if !notes.is_empty() {
            let text = serde_json::json!({"plan_notes": notes}).to_string();
            post_tool_use_feedback.push(FunctionCallOutputContentItem::InputText { text });
        }
    }
}
