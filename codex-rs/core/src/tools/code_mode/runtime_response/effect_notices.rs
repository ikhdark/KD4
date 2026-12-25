//! Owns the notices about nested calls whose outcome the script did not see.

use codex_protocol::models::FunctionCallOutputContentItem;

use crate::tools::code_mode::packet::CodeModePacketReceipt;
use crate::tools::code_mode::packet_admission::MAX_LISTED_UNSETTLED_NESTED_CALLS;
use crate::tools::code_mode::receipt_status::no_effects;

const CELL_UNKNOWN: &str = "Cell state unknown; inspect its existing handles.";
const CELL_ENDED: &str = "Cell ended; child processes may still run.";
const CELL_RUNNING: &str = "Cell still running; resume it with wait.";
const UNSETTLED_UNKNOWN: &str = "Unsettled at observation; the cell may still own these calls.";
const UNSETTLED_EFFECTS: &str = "Not settled when the cell ended; calls not marked effects:none may have taken effect.";
const UNSETTLED_READS: &str = "Read-only calls that had not returned; reissue only those still needed.";

pub(super) fn push_call_transitions(
    packet: &CodeModePacketReceipt,
    observation_failed: bool,
    terminal: bool,
    post_tool_use_feedback: &mut Vec<FunctionCallOutputContentItem>,
) {
    if !packet.nested_call_transitions.is_empty() {
        let mut transitions = serde_json::json!({"nested_call_transitions": packet.nested_call_transitions});
        let notice = if observation_failed {
            Some(CELL_UNKNOWN)
        } else if !terminal {
            Some(CELL_RUNNING)
        } else {
            (!packet.nested_call_transitions.iter().all(no_effects)).then_some(CELL_ENDED)
        };
        if let Some(notice) = notice {
            transitions["retry_safe"] = false.into();
            transitions["notice"] = notice.into();
        }
        post_tool_use_feedback.push(FunctionCallOutputContentItem::InputText {
            text: transitions.to_string(),
        });
    }
}

pub(super) fn push_unobserved_settlements(
    packet: &mut CodeModePacketReceipt,
    post_tool_use_feedback: &mut Vec<FunctionCallOutputContentItem>,
) {
    post_tool_use_feedback.extend(std::mem::take(&mut packet.unobserved_settlements));
    if packet.omitted_unobserved_settlement_count > 0 {
        post_tool_use_feedback.push(FunctionCallOutputContentItem::InputText {
            text: serde_json::json!({
                "omitted_unobserved_nested_settlements": packet.omitted_unobserved_settlement_count,
                "retry_safe": false,
            })
            .to_string(),
        });
    }
}

pub(super) fn push_unsettled_calls(
    packet: &CodeModePacketReceipt,
    observation_failed: bool,
    terminal: bool,
    pending_effects_possible: bool,
    post_tool_use_feedback: &mut Vec<FunctionCallOutputContentItem>,
) {
    // A finished script is not the outcome of nested calls it stopped waiting
    // for. Name them so the model inspects their effects instead of replaying.
    if terminal && !packet.unsettled_nested_calls.is_empty() {
        post_tool_use_feedback.push(FunctionCallOutputContentItem::InputText {
            text: serde_json::json!({"unsettled_nested_calls": {
                "count": packet.unsettled_nested_calls.len(),
                "calls": packet
                    .unsettled_nested_calls
                    .iter()
                    .take(MAX_LISTED_UNSETTLED_NESTED_CALLS)
                    .collect::<Vec<_>>(),
                "retry_safe": false,
                "notice": if observation_failed {
                    UNSETTLED_UNKNOWN
                } else if pending_effects_possible {
                    UNSETTLED_EFFECTS
                } else {
                    UNSETTLED_READS
                },
            }})
            .to_string(),
        });
    }
}
