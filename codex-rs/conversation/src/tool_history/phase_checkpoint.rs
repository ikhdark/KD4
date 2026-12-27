//! Phase checkpoint envelopes shared by runtime retirement and history projection.

use codex_protocol::models::ResponseItem;

use super::retired_index::RETIRED_OUTPUT_HELP;

pub(crate) const CHECKPOINT_TAG: &str = "<completed_phase_checkpoint>";
const CHECKPOINT_START: &str = "<completed_phase_checkpoint>\n";
const CHECKPOINT_END: &str = "\n</completed_phase_checkpoint>";

pub fn phase_checkpoint_body(text: &str) -> Option<&str> {
    text.strip_prefix(CHECKPOINT_START)?.strip_suffix(CHECKPOINT_END)
}

pub fn phase_checkpoint_text(payload: &serde_json::Value) -> String {
    format!("{CHECKPOINT_START}{payload}{CHECKPOINT_END}")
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
    /// Before the first request of a turn whose cached prompt has expired.
    ExpiredCache,
}

impl PressureRetirementTrigger {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Proactive => "proactive",
            Self::ContextLimit => "context_limit",
            Self::ModelSwitch => "model_switch",
            Self::ExpiredCache => "expired_cache",
        }
    }
}

pub fn pressure_retirement_checkpoint(
    call_ids: &[String],
    trigger: PressureRetirementTrigger,
    lifecycle: serde_json::Value,
    index: Option<String>,
) -> ResponseItem {
    let receipts = call_ids
        .iter()
        .map(|call_id| (call_id.clone(), serde_json::json!({"via": "call_id_lookup"})))
        .collect::<serde_json::Map<_, _>>();
    let mut payload = serde_json::json!({
        "source": PRESSURE_RETIREMENT_SOURCE,
        "trigger": trigger.as_str(),
        "lifecycle": lifecycle,
        "recovery_lookup": {"tool": "read_file", "path": crate::RESUME_STATE_LOCATOR,
            "filter_field": "resume_filter.call_id", "key_source": "receipts object key"},
        "receipts": receipts,
    });
    if let Some(index) = index {
        payload[INDEX_FIELD] = index.into();
    }
    developer_message(phase_checkpoint_text(&payload))
}

/// The index a trim was recorded with. Older checkpoints have none.
const INDEX_FIELD: &str = "index";

/// What the model sees in place of the newest runtime checkpoint. The pins themselves
/// do not say how to read them, so one without an index still leaves that.
pub(super) fn retired_index_message(payload: &serde_json::Value) -> Option<ResponseItem> {
    let retired = payload["receipts"].as_object().is_some_and(|receipts| !receipts.is_empty());
    let index = payload[INDEX_FIELD].as_str().or(retired.then_some(RETIRED_OUTPUT_HELP));
    index.map(|index| developer_message(index.to_owned()))
}

/// Whether a projected item is the index shown in place of this checkpoint.
pub(crate) fn is_index_of_checkpoint(checkpoint: &ResponseItem, item: &ResponseItem) -> bool {
    matches!(item, ResponseItem::Message { role, .. } if role == "developer")
        && phase_checkpoint_payload(checkpoint)
            .and_then(|payload| retired_index_message(&payload))
            .is_some_and(|index| &index == item)
}

fn developer_message(text: String) -> ResponseItem {
    ResponseItem::Message {
        id: None,
        role: "developer".to_string(),
        content: vec![codex_protocol::models::ContentItem::InputText { text }],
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
