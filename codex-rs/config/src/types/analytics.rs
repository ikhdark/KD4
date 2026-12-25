//! Owns the analytics settings table.

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;

// ===== Analytics configuration =====

/// Analytics settings loaded from config.toml. Fields are optional so we can apply defaults.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default, JsonSchema)]
#[schemars(deny_unknown_fields)]
pub struct AnalyticsConfigToml {
    /// When `false`, disables built-in OpenAI analytics across Codex product surfaces in this profile.
    /// Explicit OTLP metrics collectors are controlled by `otel.metrics_exporter` instead.
    pub enabled: Option<bool>,
}
