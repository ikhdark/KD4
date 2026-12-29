//! Owns decoding the [features] table.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;

use super::feature_configs::MultiAgentV2ConfigToml;
use super::feature_for_key;

pub(super) const UNKNOWN_FEATURE_KEY: &str = "unknown feature key in config";

/// Configuration key for operational multi-agent settings, not a feature toggle.
pub const MULTI_AGENT_V2_CONFIG_KEY: &str = "multi_agent_v2";

const INVALID_TOGGLE_PREFIX: &str = "feature `";
const INVALID_TOGGLE_SUFFIX: &str = "` must be a boolean";

/// Reads the rejected key back out of a [features] decoding error, which carries
/// no path of its own.
pub fn rejected_feature_key(message: &str) -> Option<&str> {
    message
        .strip_prefix(INVALID_TOGGLE_PREFIX)
        .and_then(|rest| rest.strip_suffix(INVALID_TOGGLE_SUFFIX))
}

/// Deserializable features table for TOML.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, JsonSchema)]
pub struct FeaturesToml {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multi_agent_v2: Option<MultiAgentV2ConfigToml>,
    /// Boolean feature toggles keyed by canonical feature name.
    #[serde(flatten, deserialize_with = "deserialize_feature_entries")]
    entries: BTreeMap<String, bool>,
}

fn deserialize_feature_entries<'de, D>(deserializer: D) -> Result<BTreeMap<String, bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let values = BTreeMap::<String, toml::Value>::deserialize(deserializer)?;
    let mut entries = BTreeMap::new();
    for (key, value) in values {
        match value {
            toml::Value::Boolean(enabled) => {
                entries.insert(key, enabled);
            }
            toml::Value::Table(_) if feature_for_key(&key).is_none() => {
                // Newer clients can send structured settings for features this
                // runtime does not implement. Ignore them like unknown toggles.
                tracing::warn!(target: super::LOG_TARGET, "{UNKNOWN_FEATURE_KEY}: {key}");
            }
            _ => {
                return Err(serde::de::Error::custom(format!(
                    "{INVALID_TOGGLE_PREFIX}{key}{INVALID_TOGGLE_SUFFIX}"
                )));
            }
        }
    }
    Ok(entries)
}

impl FeaturesToml {
    pub fn iter_entries(&self) -> impl Iterator<Item = (&str, bool)> {
        self.entries.iter().map(|(key, enabled)| (key.as_str(), *enabled))
    }
}
