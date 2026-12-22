//! Phase checkpoint envelopes shared by runtime retirement and history projection.

use codex_protocol::models::ResponseItem;

const CHECKPOINT_START: &str = "<completed_phase_checkpoint>\n";
const CHECKPOINT_END: &str = "\n</completed_phase_checkpoint>";

pub(super) fn phase_checkpoint_body(text: &str) -> Option<&str> {
    text.strip_prefix(CHECKPOINT_START)?.strip_suffix(CHECKPOINT_END)
}

pub fn phase_checkpoint_ids(item: &ResponseItem) -> Option<Vec<String>> {
    Some(
        phase_checkpoint_payload(item)?["receipts"]
            .as_object()?
            .keys()
            .cloned()
            .collect(),
    )
}

/// Source of the checkpoints the runtime records under context pressure. They
/// retire evidence exactly like explicit checkpoints, whose projection keys on
/// the receipt IDs alone, but carry no assistant conclusions.
pub(super) const PRESSURE_RETIREMENT_SOURCE: &str = "context_pressure";

/// Why the runtime retired consumed tool results. Recorded in the checkpoint
/// so a rollout can distinguish triggers without inferring them from the
/// reason of the request that follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PressureRetirementTrigger {
    /// Below the automatic-compaction limit, once re-sending the results had
    /// cost more than the cache miss retiring them causes.
    Proactive,
    /// At the automatic-compaction limit, before attempting remote compaction.
    ContextLimit,
    /// At a large model switch, before replaying history to the new model.
    ModelSwitch,
}

impl PressureRetirementTrigger {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Proactive => "proactive",
            Self::ContextLimit => "context_limit",
            Self::ModelSwitch => "model_switch",
        }
    }
}

pub fn pressure_retirement_checkpoint(
    call_ids: &[String],
    trigger: PressureRetirementTrigger,
    lifecycle: serde_json::Value,
) -> ResponseItem {
    let receipts = call_ids
        .iter()
        .map(|call_id| (call_id.clone(), serde_json::json!({"via": "call_id_lookup"})))
        .collect::<serde_json::Map<_, _>>();
    let budget_rule = match trigger {
        PressureRetirementTrigger::ModelSwitch => "Routine recoverable model-switch retirement is uncounted. The sampling budget notice reports the authoritative count.",
        _ => "Routine recoverable retirement is uncounted. Only remote compaction spends a spawned agent context event; the sampling budget notice reports the authoritative count.",
    };
    let payload = serde_json::json!({
        "source": PRESSURE_RETIREMENT_SOURCE,
        "trigger": trigger.as_str(),
        "lifecycle": lifecycle,
        "recovery_lookup": {"tool": "read_file", "path": crate::RESUME_STATE_LOCATOR,
            "filter_field": "resume_filter.call_id", "key_source": "receipts object key",
            "scope": "lookup keys, not independently authenticated artifact or semantic-review receipts"},
        "note": "The runtime retired consumed tool results to exact recovery pins. Receipts below name call lookup keys, not artifact identities. Use their filtered resume-state route; missing durable evidence remains explicitly unresolved. Retirement is not semantic review or task completion.",
        "budget_rule": budget_rule,
        "receipts": receipts,
    });
    ResponseItem::Message {
        id: None,
        role: "developer".to_string(),
        content: vec![codex_protocol::models::ContentItem::InputText {
            text: format!("{CHECKPOINT_START}{payload}{CHECKPOINT_END}"),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }
}

/// Recovery guidance quotes the last checkpoint as assistant notes; a
/// runtime retirement list is not one.
pub fn is_pressure_retirement_checkpoint_text(text: &str) -> bool {
    pressure_retirement_payload(text).is_some()
}

/// A model switch retires only tool output, not older reasoning.
pub(crate) fn pressure_reasoning_receipts(text: &str) -> Option<Vec<serde_json::Value>> {
    let mut payload = pressure_retirement_payload(text)?;
    if payload["trigger"] == PressureRetirementTrigger::ModelSwitch.as_str() {
        return None;
    }
    match payload.get_mut("lifecycle")?.get_mut("retired_reasoning")?.take() {
        serde_json::Value::Array(proofs) => Some(proofs),
        _ => None,
    }
}

fn pressure_retirement_payload(text: &str) -> Option<serde_json::Value> {
    let body = phase_checkpoint_body(text)?;
    serde_json::from_str::<serde_json::Value>(body).ok()
        .filter(|payload| payload["source"] == PRESSURE_RETIREMENT_SOURCE)
}

pub(super) fn phase_checkpoint_payload(item: &ResponseItem) -> Option<serde_json::Value> {
    let ResponseItem::Message { role, content, .. } = item else {
        return None;
    };
    if role != "developer" {
        return None;
    }
    content.iter().find_map(|part| {
        let codex_protocol::models::ContentItem::InputText { text } = part else {
            return None;
        };
        let body = phase_checkpoint_body(text)?;
        let payload = serde_json::from_str::<serde_json::Value>(body).ok()?;
        // Runtime retirement removes the entire message from sampling. Its
        // producer emits a standalone item, never a section of developer policy.
        (content.len() == 1 || payload["source"] != PRESSURE_RETIREMENT_SOURCE)
            .then_some(payload)
    })
}
