//! Owns the message part of a catalog model row and what it says about personality support.

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

use super::ModelInfo;

const PERSONALITY_PLACEHOLDER: &str = "{{ personality }}";

impl ModelInfo {
    pub fn supports_personality(&self) -> bool {
        self.model_messages
            .as_ref()
            .is_some_and(ModelMessages::supports_personality)
    }
}

/// KD4 uses the base template and variables only to detect personality support.
/// Approval and Persistent messages have their own consumers.
#[derive(Debug, Default, Serialize, Deserialize, Clone, PartialEq, Eq, TS, JsonSchema)]
pub struct ModelMessages {
    /// KD4 uses its own guidance unless the catalog explicitly supplies blank instructions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persistent_instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persistent_turn_budget: Option<PersistentTurnBudget>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persistent_cost_budget: Option<PersistentCostBudget>,
    pub instructions_template: Option<String>,
    pub instructions_variables: Option<ModelInstructionsVariables>,
    pub approvals: Option<ApprovalMessages>,
}

/// Root Persistent timing. Preserve the provider's wording for catalog round trips;
/// KD4 renders its own instructions and deadline from the timing fields.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, TS, JsonSchema)]
pub struct PersistentTurnBudget {
    pub instructions: String,
    pub deadline_template: String,
    pub budget_seconds: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_interval_seconds: Option<u32>,
}

impl PersistentTurnBudget {
    pub fn effective_refresh_interval_seconds(&self) -> Option<u32> {
        self.refresh_interval_seconds.filter(|seconds| *seconds > 0)
    }
}

/// Advisory cost units shared by a Persistent root turn and its workers.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, TS, JsonSchema)]
pub struct PersistentCostBudget {
    #[ts(type = "number")]
    pub initial_budget: serde_json::Number,
    #[ts(type = "number")]
    pub cost_per_second: serde_json::Number,
    #[ts(type = "number")]
    pub cost_per_prefill_token: serde_json::Number,
    #[ts(type = "number")]
    pub cost_per_decode_token: serde_json::Number,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_interval_seconds: Option<u32>,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, TS, JsonSchema)]
pub struct ApprovalMessages {
    pub on_request: Option<String>,
}

impl ModelMessages {
    fn has_personality_placeholder(&self) -> bool {
        self.instructions_template
            .as_ref()
            .map(|spec| spec.contains(PERSONALITY_PLACEHOLDER))
            .unwrap_or(false)
    }

    pub(super) fn supports_personality(&self) -> bool {
        self.has_personality_placeholder()
            && self
                .instructions_variables
                .as_ref()
                .is_some_and(ModelInstructionsVariables::is_complete)
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, TS, JsonSchema)]
pub struct ModelInstructionsVariables {
    pub personality_default: Option<String>,
    pub personality_friendly: Option<String>,
    pub personality_pragmatic: Option<String>,
}

impl ModelInstructionsVariables {
    pub fn is_complete(&self) -> bool {
        self.personality_default.is_some()
            && self.personality_friendly.is_some()
            && self.personality_pragmatic.is_some()
    }
}
