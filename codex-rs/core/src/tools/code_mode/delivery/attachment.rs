//! Owns attaching the delivery decision to the cell output.

use codex_code_mode::CellId;
use serde_json::Value as JsonValue;

use crate::tools::context::FunctionToolOutput;
use super::DeliveryDecision;
use super::DeliveryFailure;
use super::DeliveryHold;
use super::DeliveryRefusal;
use super::answer_text::ValidatedDelivery;

pub(in crate::tools::code_mode) async fn attach_delivery(
    exec: &super::super::ExecContext,
    call_id: &str,
    cell_id: &CellId,
    output: &mut FunctionToolOutput,
    decision: DeliveryDecision,
) {
    let decision = match decision {
        Ok(answer) => Ok(answer),
        Err(DeliveryFailure::Refusal(reason)) => Err(reason),
        Err(DeliveryFailure::Held(hold, prior)) => {
            let reason = match hold {
                DeliveryHold::Unsettled => super::NESTED_WORK_UNSETTLED.to_owned(),
                DeliveryHold::Verification(gap) => gap.ask(&exec.session, &exec.turn).await,
            };
            Err(if let Some(mut refusal) = prior {
                refusal["verification_gap"] = reason.into();
                refusal
            } else {
                serde_json::json!({"category":DeliveryRefusal::VerificationGap, "reason":reason})
            })
        }
    };
    attach_delivery_decision(exec, call_id, cell_id, output, decision);
    attach_sealed_receipt_handoff(output, &exec.turn);
}

fn attach_delivery_decision(
    exec: &super::super::ExecContext,
    call_id: &str,
    cell_id: &CellId,
    output: &mut FunctionToolOutput,
    decision: Result<Option<ValidatedDelivery>, JsonValue>,
) {
    let refusal = match decision {
        Ok(None) => return,
        Err(refusal) => refusal,
        Ok(Some(delivery)) => {
            if output.success != Some(true) {
                serde_json::json!({"category":DeliveryRefusal::FailedOutput})
            } else if output
                .essential_inline
                .contains_key(super::super::VISIBLE_OUTPUT_TRUNCATED_KEY)
            {
                serde_json::json!({"category":DeliveryRefusal::OutputTruncated})
            } else if let Some(signal) = output
                .sampling_request_signal
                .as_mut()
                .and_then(serde_json::Value::as_object_mut)
            {
                // Unlike a sealed-receipt handoff, this answer passed the cell owner's
                // command and artifact settlement checks.
                if let Some(scope) = delivery.scope {
                    scope.admit(&exec.turn, call_id);
                }
                signal.insert("explicit_completion_delivery_verified".into(), true.into());
                signal.insert("explicit_completion_message".into(), delivery.text.into());
                signal.insert("explicit_completion_text_tokens".into(), delivery.text_tokens.into());
                return;
            } else {
                serde_json::json!({"category":DeliveryRefusal::CompletionSignalUnavailable})
            }
        }
    };
    // A pending yield is not a failure. Terminal script errors and
    // termination already have their own failed lifecycle item.
    if !matches!(super::super::receipt_status(&refusal["category"]),
        Some(DeliveryRefusal::CellRunning | DeliveryRefusal::RuntimeError | DeliveryRefusal::Terminated))
    {
        let category = refusal["category"].as_str().unwrap_or("delivery refused");
        let reason = refusal["reason"].as_str().or_else(|| refusal["message"].as_str());
        let detail = reason.map_or_else(|| category.to_owned(), |reason| format!("{category}: {reason}"));
        exec.report_failure("answer delivery", call_id, cell_id.as_str(), &detail);
    }
    output
        .essential_inline
        .insert("delivery_refused".into(), refusal.clone());
    let item = codex_protocol::models::FunctionCallOutputContentItem::InputText {
        text: serde_json::json!({"delivery_refused":refusal}).to_string(),
    };
    output.body.push(item.clone());
    if let Some(canonical) = &mut output.canonical_body {
        canonical.push(item);
    }
}

/// A cell that sealed the worker's typed receipt has produced the hand-off.
/// Offer it as that turn's result so the settled cell ends the turn; the same
/// completion proof as an explicit delivery still decides whether it is used,
/// and a refused offer leaves the ordinary tool-free final generation.
fn attach_sealed_receipt_handoff(
    output: &mut FunctionToolOutput,
    turn: &crate::session::turn_context::TurnContext,
) {
    if output.success != Some(true) {
        return;
    }
    let Some(sealed) = turn
        .extension_data
        .get::<crate::agent::task_coordinator::AuthoredReceiptSealed>()
    else {
        return;
    };
    let Some(signal) = output
        .sampling_request_signal
        .as_mut()
        .and_then(serde_json::Value::as_object_mut)
    else {
        return;
    };
    if signal.contains_key("explicit_completion_message") {
        return;
    }
    let text_tokens = codex_utils_output_truncation::model_token_count(&sealed.handoff);
    signal.insert("explicit_completion_message".into(), sealed.handoff.clone().into());
    signal.insert("explicit_completion_text_tokens".into(), text_tokens.into());
}
