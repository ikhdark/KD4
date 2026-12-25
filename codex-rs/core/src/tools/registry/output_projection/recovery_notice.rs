//! Owns the recovery notice that fits the remaining room.

use codex_utils_output_truncation::approx_token_count;
use serde_json::Value;

use super::rendering::BoundedModelProjection;

pub(super) fn overflow_notice(
    direct_history_bytes: usize,
    projection_truncated: bool,
    artifact_id: &String,
    bounded: BoundedModelProjection,
    drained_content: Vec<Value>,
    deterministic_continuation_receipt: Option<
        codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt,
    >,
) -> Option<(
    bool,
    BoundedModelProjection,
    Vec<Value>,
    Option<codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt>,
)> {
    let history_overflow = bounded.rendered().len() > direct_history_bytes;
    let projection_truncated = projection_truncated || history_overflow;
    let (bounded, drained_content, deterministic_continuation_receipt) =
        if history_overflow {
            let mut compact = bounded.envelope()?.clone();
            compact.result = serde_json::json!({"selected_text":""});
            compact.omitted_sections = compact.sections.iter().map(|section| section.id.clone()).collect();
            let notice = serde_json::json!({"complete":false,"output_truncated":true,
                "artifact_id":*artifact_id,"recovery_tool":"read_tool_output"});
            let rendered = [
                notice.to_string(),
                serde_json::json!({"artifact_id":*artifact_id,"complete":false}).to_string(),
                serde_json::json!({"artifact_id":*artifact_id}).to_string(),
                r#"{"complete":false}"#.to_owned(), "{}".to_owned(),
            ].into_iter().find(|s| s.len() <= direct_history_bytes).unwrap_or_default();
            compact.model_bytes = rendered.len() as u64;
            compact.model_approximate_tokens = approx_token_count(&rendered) as u64;
            (BoundedModelProjection::Envelope { envelope: Box::new(compact), rendered }, Vec::new(), None)
        } else {
            (bounded, drained_content, deterministic_continuation_receipt)
        };
    Some((projection_truncated, bounded, drained_content, deterministic_continuation_receipt))
}
