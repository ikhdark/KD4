//! Owns decoding the [features] table, including settings kept only for compatibility.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;

use super::canonical_feature_for_key;
use super::effective_features::Features;
use super::feature_configs::MultiAgentV2ConfigToml;
use super::feature_requirement_for_key;
use super::user_settable_features;

/// Configuration key for operational multi-agent settings, not a feature toggle.
pub const MULTI_AGENT_V2_CONFIG_KEY: &str = "multi_agent_v2";

/// Deserializable features table for TOML.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, JsonSchema)]
pub struct FeaturesToml {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multi_agent_v2: Option<MultiAgentV2ConfigToml>,
    /// Boolean feature toggles keyed by canonical feature name.
    #[serde(flatten, deserialize_with = "deserialize_feature_entries")]
    entries: BTreeMap<String, bool>,
}

// A removed compatibility setting is accepted only when it requests no enforcement.
pub(super) fn removed_network_proxy_compatibility(key: &str, value: &toml::Value) -> Option<bool> {
    (key == "network_proxy").then(|| value.as_bool() == Some(false))
}

pub(super) enum FeatureEntry {
    Toggle(bool),
    IgnoredCompatibility,
    UnknownTable,
    InvalidRemovedNetworkProxy,
    InvalidToggle,
}

pub(super) fn classify_feature_entry(key: &str, value: &toml::Value) -> FeatureEntry {
    match removed_network_proxy_compatibility(key, value) {
        Some(true) => return FeatureEntry::IgnoredCompatibility,
        Some(false) => return FeatureEntry::InvalidRemovedNetworkProxy,
        None => {}
    }
    match value {
        toml::Value::Boolean(enabled) => FeatureEntry::Toggle(*enabled),
        toml::Value::Table(_) if canonical_feature_for_key(key).is_none() => {
            FeatureEntry::UnknownTable
        }
        _ => FeatureEntry::InvalidToggle,
    }
}

fn deserialize_feature_entries<'de, D>(deserializer: D) -> Result<BTreeMap<String, bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let values = BTreeMap::<String, toml::Value>::deserialize(deserializer)?;
    let mut entries = BTreeMap::new();
    for (key, value) in values {
        match classify_feature_entry(&key, &value) {
            FeatureEntry::Toggle(enabled) => {
                entries.insert(key, enabled);
            }
            FeatureEntry::IgnoredCompatibility => {}
            FeatureEntry::UnknownTable => {
                // Newer clients can send structured settings for features this
                // runtime does not implement. Ignore them like unknown toggles.
                tracing::warn!(target: super::LOG_TARGET, "unknown feature key in config: {key}");
            }
            FeatureEntry::InvalidRemovedNetworkProxy => {
                return Err(serde::de::Error::custom(
                    "network_proxy was removed; refusing to run without the requested network enforcement",
                ));
            }
            FeatureEntry::InvalidToggle => {
                return Err(serde::de::Error::custom(format!(
                    "feature `{key}` must be a boolean"
                )));
            }
        }
    }
    Ok(entries)
}

impl FeaturesToml {
    /// Keep only values that the current registry can resolve.
    pub fn retain_supported_entries(&mut self) {
        self.entries
            .retain(|key, _| feature_requirement_for_key(key).is_some());
    }

    pub fn iter_entries(&self) -> impl Iterator<Item = (&str, bool)> {
        self.entries.iter().map(|(key, enabled)| (key.as_str(), *enabled))
    }

    pub fn materialize_resolved_enabled(&mut self, features: &Features) {
        self.entries = user_settable_features()
            .map(|spec| (spec.key.to_string(), features.enabled(spec.id)))
            .collect();
    }
}
