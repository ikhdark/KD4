//! Runtime feature overrides share the policy generation and cache invalidation lock.
//! Explicit configuration and managed requirements take precedence in both projections.

use super::ConfigGenerationChanged;
use super::ConfigManager;
use codex_config::ConfigLayerStack;
use codex_core::config::Config;
use codex_features::Features;
use codex_features::user_settable_feature_for_key;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use tracing::warn;

impl ConfigManager {
    pub fn extend_runtime_feature_enablement<I>(&self, enablement: I) -> std::io::Result<()>
    where
        I: IntoIterator<Item = (String, bool)>,
    {
        self.extend_runtime_feature_enablement_inner(None, enablement)
            .map(|_| ())
    }

    pub fn extend_runtime_feature_enablement_for_generation<I>(
        &self,
        generation: u64,
        enablement: I,
    ) -> std::io::Result<bool>
    where
        I: IntoIterator<Item = (String, bool)>,
    {
        self.extend_runtime_feature_enablement_inner(Some(generation), enablement)
    }

    fn extend_runtime_feature_enablement_inner<I>(
        &self,
        generation: Option<u64>,
        enablement: I,
    ) -> std::io::Result<bool>
    where
        I: IntoIterator<Item = (String, bool)>,
    {
        // Evaluate caller-controlled iteration before taking the publication lock.
        // If it panics, neither the published map nor the cache generation changes.
        let enablement = enablement.into_iter().collect::<BTreeMap<_, _>>();
        let _policy = self.cloud_config_bundle.write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if generation.is_some_and(|generation| generation != self.policy_generation()) {
            return Err(std::io::Error::other(ConfigGenerationChanged));
        }
        let mut runtime_feature_enablement = self
            .runtime_feature_enablement
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Keep the published value complete even if staging allocation unwinds.
        let mut next = runtime_feature_enablement.clone();
        next.extend(enablement);
        if next == *runtime_feature_enablement {
            return Ok(false);
        }
        *runtime_feature_enablement = next;
        drop(runtime_feature_enablement);
        self.invalidate_load_cache_locked("runtime_feature_enablement");
        Ok(true)
    }

    pub(super) fn apply_runtime_feature_enablement(&self, config: &mut Config) {
        apply_runtime_feature_enablement(config, &self.current_runtime_feature_enablement());
    }

    pub fn apply_runtime_feature_enablement_to_features(
        &self,
        features: &mut Features,
        config_layer_stack: &ConfigLayerStack,
    ) {
        apply_runtime_feature_enablement_to_features(
            features,
            config_layer_stack,
            &self.current_runtime_feature_enablement(),
        );
    }

    fn current_runtime_feature_enablement(&self) -> BTreeMap<String, bool> {
        self.runtime_feature_enablement
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

fn protected_feature_keys(config_layer_stack: &ConfigLayerStack) -> BTreeSet<String> {
    let mut protected_features = config_layer_stack
        .effective_config()
        .get("features")
        .and_then(toml::Value::as_table)
        .map(|features| features.keys().cloned().collect::<BTreeSet<_>>())
        .unwrap_or_default();

    if let Some(feature_requirements) = config_layer_stack
        .requirements_toml()
        .feature_requirements
        .as_ref()
    {
        protected_features.extend(feature_requirements.entries.keys().cloned());
    }

    protected_features
}

fn apply_runtime_feature_enablement(
    config: &mut Config,
    runtime_feature_enablement: &BTreeMap<String, bool>,
) {
    if runtime_feature_enablement.is_empty() {
        return;
    }
    let protected_features = protected_feature_keys(&config.config_layer_stack);
    for (name, enabled) in runtime_feature_enablement {
        if protected_features.contains(name) {
            continue;
        }
        let Some(feature) = user_settable_feature_for_key(name) else {
            continue;
        };
        if let Err(err) = config.features.set_enabled(feature, *enabled) {
            warn!(
                target: super::CONFIG_MANAGER_LOG_TARGET,
                feature = name,
                error = %err,
                "failed to apply runtime feature enablement"
            );
        }
    }
}

fn apply_runtime_feature_enablement_to_features(
    features: &mut Features,
    config_layer_stack: &ConfigLayerStack,
    runtime_feature_enablement: &BTreeMap<String, bool>,
) {
    if runtime_feature_enablement.is_empty() {
        return;
    }
    let protected_features = protected_feature_keys(config_layer_stack);
    for (name, enabled) in runtime_feature_enablement {
        if protected_features.contains(name) {
            continue;
        }
        let Some(feature) = user_settable_feature_for_key(name) else {
            continue;
        };
        features.set_enabled(feature, *enabled);
    }
}
