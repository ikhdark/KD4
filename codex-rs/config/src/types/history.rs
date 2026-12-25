//! Owns whether message history is persisted.

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;

/// Compatibility settings for legacy command history. KD4 session rollouts are recorded separately.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default, JsonSchema)]
#[serde(default)]
#[schemars(deny_unknown_fields)]
pub struct History {
    /// Legacy history persistence preference; does not control session rollouts.
    pub persistence: HistoryPersistence,

    /// Legacy command history byte limit, not a rollout limit.
    pub max_bytes: Option<usize>,
}

#[derive(Serialize, Deserialize, Debug, Copy, Clone, PartialEq, Default, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum HistoryPersistence {
    /// Legacy save-all preference.
    #[default]
    SaveAll,
    /// Legacy no-history preference.
    None,
}
