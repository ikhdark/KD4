//! Owns the recovery facts a runtime reports about its effects.

use serde::Serialize;
use serde_json::Value as JsonValue;

const EFFECTS_NOT_ESTABLISHED: &str =
    "The runtime has not established which effects committed or stopped.";
const INSPECT_BEFORE_REPLAY: &str =
    "Inspect retained results and external state; do not replay the request automatically.";
const REUSE_COMMITTED_RESULT: &str =
    "Reuse the committed result; retry only work explicitly reported as uncommitted.";

/// Runtime-owned recovery facts. Cancellation never implies rollback or grants
/// permission to replay an effectful request.
#[derive(Clone, Debug, Serialize, serde::Deserialize)]
pub(crate) struct ToolEffectRecovery {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) committed_effects: Vec<JsonValue>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) uncertain_effects: Vec<String>,
    pub(crate) safe_next_actions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) observed_result: Option<JsonValue>,
}

impl ToolEffectRecovery {
    pub(crate) fn unknown(result: Option<&JsonValue>, error: Option<&str>) -> Self {
        Self {
            committed_effects: Vec::new(),
            uncertain_effects: vec![error.unwrap_or(
                EFFECTS_NOT_ESTABLISHED
            ).to_string()],
            safe_next_actions: vec![
                INSPECT_BEFORE_REPLAY.into(),
            ],
            observed_result: result.cloned(),
        }
    }

    pub(crate) fn committed(result: JsonValue) -> Self {
        Self {
            committed_effects: vec![result],
            uncertain_effects: Vec::new(),
            safe_next_actions: vec![
                REUSE_COMMITTED_RESULT
                    .into(),
            ],
            observed_result: None,
        }
    }
}
