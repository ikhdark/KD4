//! Owns the notices about nested calls whose outcome the script did not see.

use codex_protocol::models::FunctionCallOutputContentItem;

use crate::tools::code_mode::packet::CodeModePacketReceipt;
use crate::tools::code_mode::packet_admission::MAX_LISTED_UNSETTLED_NESTED_CALLS;
use crate::tools::code_mode::receipt_status::no_effects;

pub(super) fn push_call_transitions(
    packet: &CodeModePacketReceipt,
    observation_failed: bool,
    terminal: bool,
    post_tool_use_feedback: &mut Vec<FunctionCallOutputContentItem>,
) {
    if !packet.nested_call_transitions.is_empty() {
        let notice = if observation_failed {
            "Cell state is unknown. Inspect the existing cell and operation handles; do not replay the cell."
        } else if terminal
            && packet.nested_call_transitions.iter().all(no_effects)
        {
            "These invocations had no external effects. Reuse retained results and address only work still needed."
        } else {
            macro_rules! dispatch_notice {
                ($action:literal) => {
                    concat!("Invocation state from the dispatch owner; terminal does not prove child-process exit or rollback. ", $action)
                };
            }
            if terminal {
                dispatch_notice!("The cell has ended. Inspect retained results and independently issued live handles; do not resume or replay the cell.")
            } else {
                dispatch_notice!("Resume this cell through its existing handle; do not relaunch its work.")
            }
        };
        post_tool_use_feedback.push(FunctionCallOutputContentItem::InputText {
            text: serde_json::json!({"nested_call_transitions": packet.nested_call_transitions,
                "notice": notice}).to_string(),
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
                    "These calls were unsettled at observation. The cell may still own them; inspect the existing handles before any further work. Do not replay the cell."
                } else if pending_effects_possible {
                    "Some nested calls had not settled when the cell ended and may have effects. Inspect current state for calls not marked effects:none before retrying, and do not replay the cell."
                } else {
                    "These read-only calls had not returned when the cell ended. They had no external effects; reissue only reads still needed."
                },
            }})
            .to_string(),
        });
    }
}
