//! Owns an answer kept while its evidence is recovered.

use std::sync::Arc;

use super::answer_text::ValidatedDelivery;
use crate::session::turn_context::TurnContext;
use serde_json::Value as JsonValue;
use super::CodeModeDeliveryIntent;
use super::DeliveryRefusal;
use super::super::output_budget::packet_output_limit;

const RETAINED_ANSWER_DISCARDED: &str =
    "discarded as stale; recover the evidence and print a new answer.";
const RETAINED_ANSWER_KEPT: &str =
    "kept; once recovered, a deliver cell that prints nothing delivers it unchanged. Print a new answer instead if the recovered evidence changes it.";
const RETAINED_ANSWER_STALE: &str =
    "input, candidate, review scope or output schema changed after the refusal; print the answer";

/// A finished answer whose delivery waited only on evidence recovery. Once the
/// evidence is recovered, a deliver cell that prints nothing delivers it
/// unchanged, so the model does not compose the same answer twice.
pub(in crate::tools::code_mode) struct RetainedDeliveryAnswer {
    pub(super) delivery: ValidatedDelivery,
    pub(super) schema: Option<Arc<crate::session::turn_context::PreparedOutputSchema>>,
    pub(super) input_activity: tokio::sync::watch::Receiver<crate::session::InputQueueActivity>,
}

pub(super) fn resolve_retained_answer(
    turn: &TurnContext,
    limit: usize,
    mut admission: std::sync::MutexGuard<'_, super::super::CodeModePacketAdmission>,
    intent: CodeModeDeliveryIntent,
    recovery: Option<JsonValue>,
    review: Result<Option<crate::session::candidate_review::DeliveryScope>, String>,
    delivery: Result<ValidatedDelivery, JsonValue>,
) -> Result<Option<ValidatedDelivery>, JsonValue> {
    let retained_answers = &mut admission.retained_answers;
    let stale = delivery.is_err() && retained_answers.get(&turn.sub_id).is_some_and(|retained| {
        let same_review = match (&retained.delivery.review, review.as_ref().ok().and_then(Option::as_ref)) {
            (None, None) => true,
            (Some(old), Some(current)) => old.matches(current),
            _ => false,
        };
        !same_review || retained.schema != intent.schema || retained.input_activity.has_changed().unwrap_or(true)
    });
    if stale {
        retained_answers.remove(&turn.sub_id);
    }
    if let Some(mut refusal) = recovery {
        if let Ok(delivery) = delivery {
            retained_answers.insert(
                turn.sub_id.clone(),
                RetainedDeliveryAnswer {
                    delivery,
                    schema: intent.schema.clone(),
                    input_activity: intent.input_activity,
                },
            );
        }
        if stale {
            refusal["retained_answer"] = RETAINED_ANSWER_DISCARDED.into();
        } else if retained_answers.contains_key(&turn.sub_id) {
            refusal["retained_answer"] = RETAINED_ANSWER_KEPT.into();
        }
        return Err(refusal);
    }
    let mut refusal = match delivery {
        Ok(delivery) => {
            retained_answers.remove(&turn.sub_id);
            return Ok(Some(delivery));
        }
        Err(refusal) => refusal,
    };
    let empty_retry = super::super::receipt_status(&refusal["category"]) == Some(DeliveryRefusal::EmptyOutput);
    if stale {
        return if empty_retry {
            Err(serde_json::json!({"category":DeliveryRefusal::RetainedAnswerStale,
                "reason":RETAINED_ANSWER_STALE}))
        } else {
            Err(refusal)
        };
    }
    let Some(retained) = retained_answers.get(&turn.sub_id) else {
        return Err(refusal);
    };
    if !empty_retry {
        // Refuse invalid replacement output without consuming the prior answer.
        refusal["retained_answer"] = "kept".into();
        return Err(refusal);
    }
    let required_tokens = retained.delivery.text_tokens;
    if required_tokens > limit {
        // A smaller retry budget does not invalidate an otherwise fresh
        // answer. Keep it for another empty retry with an adequate budget.
        return Err(serde_json::json!({
            "category": DeliveryRefusal::OutputBudget,
            "limit": limit,
            "required_tokens": required_tokens,
            "max_retry_tokens": packet_output_limit(turn),
            "retained_answer": "kept",
        }));
    }
    Ok(retained_answers.remove(&turn.sub_id).map(|retained| retained.delivery))
}
