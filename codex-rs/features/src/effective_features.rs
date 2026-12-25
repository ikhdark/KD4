//! Owns the effective set of enabled features.

use super::Feature;
use super::Stage;
use super::canonical_feature_for_key;
use super::features_toml::FeaturesToml;
use crate::FEATURES;

/// Holds the effective set of enabled features.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Features {
    enabled: u128,
}

impl Features {
    /// Starts with built-in defaults.
    pub fn with_defaults() -> Self {
        let mut features = Self::default();
        for spec in FEATURES {
            if spec.default_enabled {
                features.enable(spec.id);
            }
        }
        features
    }

    pub fn enabled(&self, f: Feature) -> bool {
        self.enabled & (1_u128 << f as u32) != 0
    }

    pub fn enable(&mut self, f: Feature) -> &mut Self {
        self.enabled |= 1_u128 << f as u32;
        self
    }

    pub fn disable(&mut self, f: Feature) -> &mut Self {
        self.enabled &= !(1_u128 << f as u32);
        self
    }

    pub fn set_enabled(&mut self, f: Feature, enabled: bool) -> &mut Self {
        if enabled {
            self.enable(f)
        } else {
            self.disable(f)
        }
    }

    /// Emit non-default public feature states without selecting a telemetry transport.
    pub fn emit_metrics(&self, mut emit: impl FnMut(&'static str, bool)) {
        for feature in FEATURES {
            if matches!(feature.stage, Stage::Internal) {
                continue;
            }
            let enabled = self.enabled(feature.id);
            if enabled != feature.default_enabled {
                emit(feature.key, enabled);
            }
        }
    }

    /// Profiles and overrides are merged by the config loader before feature resolution.
    pub fn from_toml(config: Option<&FeaturesToml>) -> Self {
        let mut features = Self::with_defaults();
        for (key, enabled) in config.into_iter().flat_map(FeaturesToml::iter_entries) {
            match canonical_feature_for_key(key) {
                Some(feature) if matches!(feature.stage(), Stage::Internal) => {
                    tracing::warn!(target: super::LOG_TARGET, "internal feature key cannot be set in user config: {key}");
                }
                Some(feature) => {
                    features.set_enabled(feature, enabled);
                }
                None => {
                    tracing::warn!(target: super::LOG_TARGET, "{}: {key}", super::features_toml::UNKNOWN_FEATURE_KEY);
                }
            }
        }
        features
    }

    pub fn enabled_features(&self) -> Vec<Feature> {
        let mut enabled = Vec::with_capacity(self.enabled.count_ones() as usize);
        enabled.extend(
            FEATURES
                .iter()
                .map(|spec| spec.id)
                .filter(|feature| self.enabled(*feature)),
        );
        // Registry presentation order differs from Feature's derived Ord. Preserve
        // the ordering callers received from the previous BTreeSet representation.
        enabled.sort_unstable();
        enabled
    }
}
