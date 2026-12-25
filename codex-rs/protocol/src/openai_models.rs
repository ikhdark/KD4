//! Shared model metadata types exchanged between Codex services and clients.
//!
//! These types are serialized across core, TUI, app-server, and SDK boundaries, so field defaults
//! are used to preserve compatibility when older payloads omit newly introduced attributes.

use std::collections::HashSet;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use strum_macros::Display;
use strum_macros::EnumIter;
use tracing::warn;
use ts_rs::TS;

use crate::config_types::ReasoningSummary;
use crate::config_types::Verbosity;

mod context_budget;
mod instruction_template;
mod presets;
mod reasoning_effort;
mod service_tier;

pub use presets::{
    ModelAvailabilityNux, ModelInfoUpgrade, ModelPreset, ModelUpgrade, ModelVisibility,
};
pub use instruction_template::ApprovalMessages;
pub use instruction_template::ModelInstructionsVariables;
pub use instruction_template::ModelMessages;
pub use instruction_template::PERSONALITY_PLACEHOLDER;
pub use reasoning_effort::ReasoningEffort;
pub use service_tier::SPEED_TIER_FAST;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

/// Canonical user-input modality tags advertised by a model.
#[derive(
    Debug,
    Serialize,
    Deserialize,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Display,
    JsonSchema,
    TS,
    EnumIter,
    Hash,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum InputModality {
    /// Plain text turns and tool payloads.
    Text,
    /// Image attachments included in user turns.
    Image,
}

/// Missing capability metadata does not establish image support.
pub fn default_input_modalities() -> Vec<InputModality> {
    vec![InputModality::Text]
}

/// A reasoning effort option that can be surfaced for a model.
#[derive(Debug, Clone, Deserialize, Serialize, TS, JsonSchema, PartialEq, Eq)]
pub struct ReasoningEffortPreset {
    /// Effort level that the model supports.
    pub effort: ReasoningEffort,
    /// Short human description shown next to the effort in UIs.
    pub description: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, TS, JsonSchema, PartialEq, Eq)]
pub struct ModelServiceTier {
    pub id: String,
    pub name: String,
    pub description: String,
}

/// Provider preferences are advisory; they do not enable tools or grant access.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, TS, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ModelAgentVersion {
    Disabled,
    V1,
    V2,
    V3,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Deserialize, Serialize, TS, JsonSchema, PartialEq, Eq)]
pub struct ModelAccessPrograms {
    pub cyber: Vec<String>,
    #[serde(default)]
    pub daybreak_availability: Option<String>,
}

/// Server-provided truncation policy metadata for a model.
#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, TS, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TruncationMode {
    Bytes,
    Tokens,
}

fn deserialize_input_modalities<'de, D>(deserializer: D) -> Result<Vec<InputModality>, D::Error>
where
    D: Deserializer<'de>,
{
    // Providers may advertise modalities this client cannot compose yet. Keep
    // supported capabilities without rejecting the entire model catalog or
    // claiming support for the unknown ones. Non-string entries remain invalid.
    let values = Vec::<String>::deserialize(deserializer)?;
    let advertised = values.len();
    let supported: Vec<_> = values
        .into_iter()
        .filter_map(|value| serde_json::from_value(serde_json::Value::String(value)).ok())
        .collect();
    let unsupported = advertised - supported.len();
    if unsupported != 0 {
        warn!(unsupported, "ignoring unsupported model input modalities");
    }
    Ok(supported)
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, TS, JsonSchema)]
pub struct TruncationPolicyConfig {
    pub mode: TruncationMode,
    pub limit: i64,
}

impl TruncationPolicyConfig {
    pub const fn bytes(limit: i64) -> Self {
        Self {
            mode: TruncationMode::Bytes,
            limit,
        }
    }

    pub const fn tokens(limit: i64) -> Self {
        Self {
            mode: TruncationMode::Tokens,
            limit,
        }
    }
}

const fn default_effective_context_window_percent() -> i64 {
    95
}

const fn default_true() -> bool {
    true
}

fn invalid_catalog_identifier(id: &str) -> bool {
    id.is_empty() || id.trim() != id || id.chars().any(char::is_control)
}

/// Opaque response validators. A row validator never validates the entire catalog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelCatalogHint {
    Catalog(String),
    Model(String),
    Both { catalog: String, model: String },
}

fn deserialize_model_etag<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    // An unusable optional cache validator cannot invalidate discovery.
    Ok(match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::String(tag) if !tag.trim().is_empty() => Some(tag),
        _ => None,
    })
}

/// Model metadata returned by the Codex backend `/models` endpoint.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, TS, JsonSchema)]
pub struct ModelInfo {
    pub slug: String,
    /// Discovery metadata retained in the local cache, not part of the picker schema.
    #[serde(default, deserialize_with = "deserialize_model_etag", skip_serializing_if = "Option::is_none")]
    #[schemars(skip)]
    #[ts(skip)]
    pub model_etag: Option<String>,
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_specialty: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multi_agent_version: Option<ModelAgentVersion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_access_programs: Option<ModelAccessPrograms>,
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_reasoning_level: Option<ReasoningEffort>,
    pub supported_reasoning_levels: Vec<ReasoningEffortPreset>,
    /// Provider-selected inference effort for Ultra, if supported by this model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multi_agent_reasoning_effort: Option<ReasoningEffort>,
    pub visibility: ModelVisibility,
    pub priority: i32,
    #[serde(default)]
    pub additional_speed_tiers: Vec<String>,
    #[serde(default)]
    pub service_tiers: Vec<ModelServiceTier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_service_tier: Option<String>,
    pub availability_nux: Option<ModelAvailabilityNux>,
    pub upgrade: Option<ModelInfoUpgrade>,
    pub base_instructions: String,
    /// Runtime provenance only: authored catalog/config text must never be refreshed.
    #[serde(skip)]
    #[schemars(skip)]
    #[ts(skip)]
    pub uses_default_base_instructions: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_messages: Option<ModelMessages>,
    /// Whether the model needs the generic Apps usage block. A catalog that
    /// does not say is assumed to need it.
    #[serde(default = "default_true")]
    pub include_apps_usage_instructions: bool,
    /// Whether the model needs the generic Plugins usage block.
    #[serde(default = "default_true")]
    pub include_plugin_usage_instructions: bool,
    pub supports_reasoning_summaries: bool,
    /// Whether positional configuration updates can change effort without rebasing the prompt.
    #[serde(default)]
    pub supports_reasoning_effort_updates: bool,
    #[serde(default)]
    pub default_reasoning_summary: ReasoningSummary,
    pub support_verbosity: bool,
    pub default_verbosity: Option<Verbosity>,
    pub truncation_policy: TruncationPolicyConfig,
    #[serde(default)]
    pub supports_image_detail_original: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<i64>,
    /// Maximum context window allowed for config overrides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_context_window: Option<i64>,
    /// Token threshold for automatic compaction. With a known context window,
    /// the default and upper bound are the lesser of 90% of that window and
    /// the model's effective input window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_compact_token_limit: Option<i64>,
    /// Opaque identifier for compaction-compatible model configurations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comp_hash: Option<String>,
    /// Percentage of the context window considered usable for inputs, after
    /// reserving headroom for system prompts, tool overhead, and model output.
    #[serde(default = "default_effective_context_window_percent")]
    pub effective_context_window_percent: i64,
    /// Input modalities accepted by the backend for this model.
    #[serde(deserialize_with = "deserialize_input_modalities")]
    pub input_modalities: Vec<InputModality>,
    #[serde(default)]
    pub supports_search_tool: bool,
    /// Bound by a fresh, exact lookup. This proof is never serialized.
    #[serde(skip)]
    #[schemars(skip)]
    #[ts(skip)]
    pub catalog_identity: Option<String>,
    /// In-process scope fence for delayed hints across account switches.
    #[serde(skip)]
    #[schemars(skip)]
    #[ts(skip)]
    pub catalog_generation: u64,
}

impl ModelInfo {
    /// Validate model-owned capabilities before activating a descriptor.
    /// Tool-output truncation has a different, intentionally zero-clamping policy.
    pub fn validate_capabilities(&self) -> Result<(), String> {
        if invalid_catalog_identifier(&self.slug) {
            return Err(format!("invalid model slug {:?}", self.slug));
        }
        if self.resolved_context_window().is_none() {
            return Err(format!("model `{}`: catalog did not provide a context window", self.slug));
        }
        if !self.input_modalities.contains(&InputModality::Text) {
            return Err(format!("model `{}`: catalog did not advertise text input", self.slug));
        }
        // Modern and legacy tiers can intentionally overlap (e.g. Fast).
        self.validate_tier_ids(
            "service_tiers",
            self.service_tiers.iter().map(|tier| tier.id.as_str()),
        )?;
        self.validate_tier_ids(
            "additional_speed_tiers",
            self.additional_speed_tiers.iter().map(String::as_str),
        )?;
        for (field, value) in [
            ("context_window", self.context_window),
            ("max_context_window", self.max_context_window),
            ("auto_compact_token_limit", self.auto_compact_token_limit),
        ] {
            if let Some(value) = value
                && value <= 0
            {
                return Err(format!(
                    "model `{}`: {field} must be positive, got {value}",
                    self.slug
                ));
            }
        }
        if let (Some(window), Some(max)) = (self.context_window, self.max_context_window)
            && window > max
        {
            return Err(format!(
                "model `{}`: context_window {window} exceeds max_context_window {max}",
                self.slug
            ));
        }
        if !(1..=100).contains(&self.effective_context_window_percent) {
            return Err(format!(
                "model `{}`: effective_context_window_percent must be in 1..=100, got {}",
                self.slug, self.effective_context_window_percent,
            ));
        }
        if self.auto_compact_token_limit() == Some(0) {
            return Err(format!(
                "model `{}`: context window and headroom yield a zero automatic compaction budget",
                self.slug
            ));
        }
        // An empty list need not describe all provider capabilities. A nonempty
        // list, however, must not contradict an explicit default.
        if let Some(default) = &self.default_reasoning_level
            && !self.supported_reasoning_levels.is_empty()
            && !self
                .supported_reasoning_levels
                .iter()
                .any(|level| {
                    &level.effort == default
                        || matches!(
                            (default, &level.effort),
                            (ReasoningEffort::Max, ReasoningEffort::Ultra)
                                | (ReasoningEffort::Ultra, ReasoningEffort::Max)
                        )
                })
        {
            return Err(format!(
                "model `{}`: default reasoning effort `{default}` is not advertised as supported",
                self.slug
            ));
        }
        if let Some(tier) = self.default_service_tier.as_deref()
            && !self.accepts_configured_service_tier(tier)
        {
            return Err(format!(
                "model `{}`: default service tier `{tier}` is not supported",
                self.slug
            ));
        }
        Ok(())
    }

    fn validate_tier_ids<'a>(
        &self,
        field: &str,
        tiers: impl Iterator<Item = &'a str>,
    ) -> Result<(), String> {
        let mut seen = HashSet::new();
        for tier in tiers {
            if invalid_catalog_identifier(tier) || !seen.insert(tier) {
                return Err(format!(
                    "model `{}`: {field} has an invalid or duplicate id {tier:?}",
                    self.slug
                ));
            }
        }
        Ok(())
    }

}

/// Response wrapper for `/models`.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, TS, JsonSchema, Default)]
pub struct ModelsResponse {
    pub models: Vec<ModelInfo>,
}
