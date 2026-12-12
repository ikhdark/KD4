//! Shared model metadata types exchanged between Codex services and clients.
//!
//! These types are serialized across core, TUI, app-server, and SDK boundaries, so field defaults
//! are used to preserve compatibility when older payloads omit newly introduced attributes.

use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;

use schemars::JsonSchema;
use schemars::r#gen::SchemaGenerator;
use schemars::schema::InstanceType;
use schemars::schema::Metadata;
use schemars::schema::Schema;
use schemars::schema::SchemaObject;
use schemars::schema::StringValidation;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde::Serializer;
use serde::de::Error;
use strum_macros::Display;
use strum_macros::EnumIter;
use tracing::warn;
use ts_rs::TS;

use crate::config_types::Personality;
use crate::config_types::ReasoningSummary;
use crate::config_types::SERVICE_TIER_DEFAULT_REQUEST_VALUE;
use crate::config_types::ServiceTier;
use crate::config_types::Verbosity;

const PERSONALITY_PLACEHOLDER: &str = "{{ personality }}";
pub const SPEED_TIER_FAST: &str = "fast";

/// See https://platform.openai.com/docs/guides/reasoning?api-mode=responses#get-started-with-reasoning
#[derive(Debug, Default, Clone, PartialEq, Eq, TS, Hash)]
#[ts(type = "string")]
pub enum ReasoningEffort {
    None,
    Minimal,
    Low,
    #[default]
    Medium,
    High,
    XHigh,
    Max,
    Ultra,
    /// A model-defined effort value that this client does not know yet.
    Custom(String),
}

impl ReasoningEffort {
    /// Returns the exact value used on the wire.
    pub fn as_str(&self) -> &str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
            Self::Ultra => "ultra",
            Self::Custom(effort) => effort,
        }
    }
}

impl fmt::Display for ReasoningEffort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl JsonSchema for ReasoningEffort {
    fn schema_name() -> String {
        "ReasoningEffort".to_string()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        Schema::Object(SchemaObject {
            instance_type: Some(InstanceType::String.into()),
            metadata: Some(Box::new(Metadata {
                description: Some(
                    "A non-empty reasoning effort value advertised by the model.".to_string(),
                ),
                ..Default::default()
            })),
            string: Some(Box::new(StringValidation {
                min_length: Some(1),
                ..Default::default()
            })),
            ..Default::default()
        })
    }
}

impl Serialize for ReasoningEffort {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ReasoningEffort {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let effort = String::deserialize(deserializer)?;
        effort.parse().map_err(D::Error::custom)
    }
}

impl FromStr for ReasoningEffort {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "none" => Ok(Self::None),
            "minimal" => Ok(Self::Minimal),
            "low" => Ok(Self::Low),
            "medium" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "xhigh" => Ok(Self::XHigh),
            "max" => Ok(Self::Max),
            "ultra" => Ok(Self::Ultra),
            "" => Err("reasoning_effort must not be empty".to_string()),
            effort => Ok(Self::Custom(effort.to_string())),
        }
    }
}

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

#[derive(Debug, Clone, Deserialize, Serialize, TS, JsonSchema, PartialEq)]
pub struct ModelUpgrade {
    pub id: String,
    pub migration_config_key: String,
    pub model_link: Option<String>,
    pub upgrade_copy: Option<String>,
    pub migration_markdown: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "optional_retirement")]
    #[schemars(with = "Option<String>")]
    #[ts(type = "string", optional)]
    pub retirement_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Clone, Deserialize, Serialize, TS, JsonSchema, PartialEq, Eq)]
pub struct ModelAvailabilityNux {
    pub message: String,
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

/// Metadata describing a Codex-supported model.
#[derive(Debug, Clone, Deserialize, Serialize, TS, JsonSchema, PartialEq)]
pub struct ModelPreset {
    /// Stable identifier for the preset.
    pub id: String,
    /// Model slug (e.g., "gpt-5").
    pub model: String,
    /// Display name shown in UIs.
    pub display_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_specialty: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multi_agent_version: Option<ModelAgentVersion>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_access_programs: Option<ModelAccessPrograms>,
    /// Short human description shown in UIs.
    pub description: String,
    /// Reasoning effort applied when none is explicitly chosen.
    pub default_reasoning_effort: ReasoningEffort,
    /// Supported reasoning effort options.
    pub supported_reasoning_efforts: Vec<ReasoningEffortPreset>,
    /// Whether this model supports personality-specific instructions.
    #[serde(default)]
    pub supports_personality: bool,
    /// Deprecated: use `service_tiers` instead.
    #[serde(default)]
    pub additional_speed_tiers: Vec<String>,
    /// Service tiers this model can run with.
    #[serde(default)]
    pub service_tiers: Vec<ModelServiceTier>,
    /// Catalog default service tier id for this model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_service_tier: Option<String>,
    /// Whether this is the default model for new users.
    pub is_default: bool,
    /// recommended upgrade model
    pub upgrade: Option<ModelUpgrade>,
    /// Whether this preset should appear in the picker UI.
    pub show_in_picker: bool,
    /// Availability NUX shown when this preset becomes accessible to the user.
    pub availability_nux: Option<ModelAvailabilityNux>,
    /// Input modalities accepted when composing user turns for this preset.
    #[serde(
        default = "default_input_modalities",
        deserialize_with = "deserialize_input_modalities"
    )]
    pub input_modalities: Vec<InputModality>,
}

/// Visibility of a model in the picker or APIs.
#[derive(
    Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, TS, JsonSchema, EnumIter, Display,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum ModelVisibility {
    List,
    Hide,
    None,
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

/// Model metadata returned by the Codex backend `/models` endpoint.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, TS, JsonSchema)]
pub struct ModelInfo {
    pub slug: String,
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
    #[serde(default)]
    pub include_skills_usage_instructions: bool,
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

    pub fn resolved_context_window(&self) -> Option<i64> {
        self.context_window.or(self.max_context_window)
    }

    /// Input capacity after reserving the configured headroom.
    pub fn effective_context_window(&self) -> Option<i64> {
        self.resolved_context_window().map(|window| {
            let percent = self.effective_context_window_percent;
            if (1..=100).contains(&percent) {
                // The scaled result fits in i64, but the intermediate product may not.
                ((i128::from(window) * i128::from(percent)) / 100) as i64
            } else {
                // Preserve the legacy result for callers that bypass capability validation.
                window.saturating_mul(percent) / 100
            }
        })
    }

    pub fn auto_compact_token_limit(&self) -> Option<i64> {
        let context_limit = self
            .resolved_context_window()
            .zip(self.effective_context_window())
            .map(|(context_window, effective_window)| {
                let default_limit = ((i128::from(context_window) * 9) / 10) as i64;
                default_limit.min(effective_window)
            });
        let config_limit = self.auto_compact_token_limit;
        if let Some(context_limit) = context_limit {
            return Some(
                config_limit.map_or(context_limit, |limit| std::cmp::min(limit, context_limit)),
            );
        }
        config_limit
    }

    pub fn supports_personality(&self) -> bool {
        self.model_messages
            .as_ref()
            .is_some_and(ModelMessages::supports_personality)
    }

    pub fn get_model_instructions(&self, personality: Option<Personality>) -> String {
        if let Some(model_messages) = &self.model_messages
            && let Some(template) = &model_messages.instructions_template
        {
            // if we have a template, always use it
            let personality_message = model_messages
                .personality_message(personality)
                .unwrap_or_default();
            template.replace(PERSONALITY_PLACEHOLDER, personality_message)
        } else if let Some(personality) = personality {
            warn!(
                model = %self.slug,
                %personality,
                "Model personality requested but model_messages is missing, falling back to base instructions."
            );
            self.base_instructions.clone()
        } else {
            self.base_instructions.clone()
        }
    }
}

/// A strongly-typed template for assembling model instructions and developer messages. If
/// instructions_* is populated and valid, it will override base_instructions.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, TS, JsonSchema)]
pub struct ModelMessages {
    pub instructions_template: Option<String>,
    pub instructions_variables: Option<ModelInstructionsVariables>,
    pub approvals: Option<ApprovalMessages>,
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

    fn supports_personality(&self) -> bool {
        self.has_personality_placeholder()
            && self
                .instructions_variables
                .as_ref()
                .is_some_and(ModelInstructionsVariables::is_complete)
    }

    pub fn get_personality_message(&self, personality: Option<Personality>) -> Option<String> {
        self.personality_message(personality).map(str::to_owned)
    }

    fn personality_message(&self, personality: Option<Personality>) -> Option<&str> {
        self.instructions_variables
            .as_ref()
            .and_then(|variables| variables.personality_message(personality))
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

    pub fn get_personality_message(&self, personality: Option<Personality>) -> Option<String> {
        self.personality_message(personality).map(str::to_owned)
    }

    fn personality_message(&self, personality: Option<Personality>) -> Option<&str> {
        match personality {
            Some(Personality::None) => Some(""),
            Some(Personality::Friendly) => self.personality_friendly.as_deref(),
            Some(Personality::Pragmatic) => self.personality_pragmatic.as_deref(),
            None => self.personality_default.as_deref(),
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, TS, JsonSchema)]
pub struct ModelInfoUpgrade {
    pub model: String,
    pub migration_markdown: String,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "optional_retirement")]
    #[schemars(with = "Option<String>")]
    #[ts(type = "string", optional)]
    pub retirement_at: Option<chrono::DateTime<chrono::Utc>>,
}

// Retirement is advisory. A malformed date must not invalidate the entire catalog.
fn optional_retirement<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<chrono::DateTime<chrono::Utc>>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(value.as_str().and_then(|date| date.parse().ok()))
}

impl From<&ModelUpgrade> for ModelInfoUpgrade {
    fn from(upgrade: &ModelUpgrade) -> Self {
        ModelInfoUpgrade {
            model: upgrade.id.clone(),
            migration_markdown: upgrade.migration_markdown.clone().unwrap_or_default(),
            retirement_at: upgrade.retirement_at,
        }
    }
}

/// Response wrapper for `/models`.
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq, TS, JsonSchema, Default)]
pub struct ModelsResponse {
    pub models: Vec<ModelInfo>,
}

// convert ModelInfo to ModelPreset
impl From<ModelInfo> for ModelPreset {
    fn from(info: ModelInfo) -> Self {
        let supports_personality = info.supports_personality();
        let upgrade = info.upgrade.map(|upgrade| ModelUpgrade {
            id: upgrade.model,
            migration_config_key: info.slug.clone(),
            // todo(aibrahim): add the model link here.
            model_link: None,
            upgrade_copy: None,
            migration_markdown: Some(upgrade.migration_markdown),
            retirement_at: upgrade.retirement_at,
        });
        ModelPreset {
            id: info.slug.clone(),
            model: info.slug,
            display_name: info.display_name,
            model_specialty: info.model_specialty,
            multi_agent_version: info.multi_agent_version,
            available_access_programs: info.available_access_programs,
            description: info.description.unwrap_or_default(),
            default_reasoning_effort: info
                .default_reasoning_level
                .unwrap_or(ReasoningEffort::None),
            supported_reasoning_efforts: info.supported_reasoning_levels,
            supports_personality,
            additional_speed_tiers: info.additional_speed_tiers,
            service_tiers: info.service_tiers,
            default_service_tier: info.default_service_tier,
            is_default: false, // default is the highest priority available model
            upgrade,
            show_in_picker: info.visibility == ModelVisibility::List,
            availability_nux: info.availability_nux,
            input_modalities: info.input_modalities,
        }
    }
}

impl From<&ModelInfo> for ModelPreset {
    fn from(info: &ModelInfo) -> Self {
        let supports_personality = info.supports_personality();
        ModelPreset {
            id: info.slug.clone(),
            model: info.slug.clone(),
            display_name: info.display_name.clone(),
            model_specialty: info.model_specialty.clone(),
            multi_agent_version: info.multi_agent_version,
            available_access_programs: info.available_access_programs.clone(),
            description: info.description.clone().unwrap_or_default(),
            default_reasoning_effort: info
                .default_reasoning_level
                .clone()
                .unwrap_or(ReasoningEffort::None),
            supported_reasoning_efforts: info.supported_reasoning_levels.clone(),
            supports_personality,
            additional_speed_tiers: info.additional_speed_tiers.clone(),
            service_tiers: info.service_tiers.clone(),
            default_service_tier: info.default_service_tier.clone(),
            is_default: false,
            upgrade: info.upgrade.as_ref().map(|upgrade| ModelUpgrade {
                id: upgrade.model.clone(),
                migration_config_key: info.slug.clone(),
                model_link: None,
                upgrade_copy: None,
                migration_markdown: Some(upgrade.migration_markdown.clone()),
                retirement_at: upgrade.retirement_at,
            }),
            show_in_picker: info.visibility == ModelVisibility::List,
            availability_nux: info.availability_nux.clone(),
            input_modalities: info.input_modalities.clone(),
        }
    }
}

fn supports_service_tier(
    service_tiers: &[ModelServiceTier],
    additional_speed_tiers: &[String],
    service_tier: &str,
) -> bool {
    // Legacy Fast metadata remains additive when a catalog also supplies modern tiers.
    service_tiers.iter().any(|tier| tier.id == service_tier)
        || (service_tier == ServiceTier::Fast.request_value()
            && additional_speed_tiers
                .iter()
                .any(|tier| tier == SPEED_TIER_FAST))
}

impl ModelInfo {
    /// Standard is a routing preference; named tiers require catalog support.
    pub fn accepts_configured_service_tier(&self, service_tier: &str) -> bool {
        service_tier == SERVICE_TIER_DEFAULT_REQUEST_VALUE || self.supports_service_tier(service_tier)
    }

    pub fn validate_explicit_flex(&self, service_tier: Option<&str>) -> Result<(), String> {
        if service_tier != Some(ServiceTier::Flex.request_value())
            || self.supports_service_tier(ServiceTier::Flex.request_value())
        {
            return Ok(());
        }
        let alternatives = std::iter::once(SERVICE_TIER_DEFAULT_REQUEST_VALUE)
            .chain(self.service_tiers.iter().map(|tier| tier.id.as_str()))
            .collect::<Vec<_>>()
            .join(", ");
        Err(format!(
            "Flex routing is not advertised for model `{}`. Choose one of: {alternatives}.",
            self.slug
        ))
    }

    pub fn supports_service_tier(&self, service_tier: &str) -> bool {
        supports_service_tier(
            &self.service_tiers,
            &self.additional_speed_tiers,
            service_tier,
        )
    }

    pub fn service_tier_for_request(&self, service_tier: Option<String>) -> Option<String> {
        service_tier.filter(|service_tier| {
            if self.accepts_configured_service_tier(service_tier) {
                return true;
            }
            // Session callers surface a user-facing warning before filtering.
            // Keep the final transport guard observable for other callers too.
            tracing::warn!(
                model = %self.slug,
                service_tier = %service_tier,
                "omitting service tier not advertised as supported by the request model"
            );
            false
        })
    }
}

impl ModelPreset {

    /// Recompute the single default preset using picker visibility.
    ///
    /// The first picker-visible model wins; if none are picker-visible, the first model wins.
    pub fn mark_default_by_picker_visibility(models: &mut [ModelPreset]) {
        for preset in models.iter_mut() {
            preset.is_default = false;
        }
        if let Some(default) = models.iter_mut().find(|preset| preset.show_in_picker) {
            default.is_default = true;
        } else if let Some(default) = models.first_mut() {
            default.is_default = true;
        }
    }
}

