use crate::FeatureEntry;
use crate::Features;
use crate::MULTI_AGENT_V2_CONFIG_KEY;
use crate::MultiAgentV2ConfigToml;
use crate::Stage;
use crate::canonical_feature_for_key;
use crate::classify_feature_entry;
use crate::feature_for_key;
use crate::removed_network_proxy_compatibility;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::WarningEvent;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use toml::Table;

pub fn unknown_features_warning_event(
    effective_features: Option<&Table>,
    config_path: &str,
) -> Option<Event> {
    unknown_features_warning_event_with_origins(effective_features, config_path, |_| None)
}

/// As [`unknown_features_warning_event`], but attributing each key to the
/// configuration layer that actually set it.
///
/// `feature_key_origin` maps a feature key to a rendered layer description (for
/// example `"enterprise-managed (Acme, 42)"`), or `None` when the key came from
/// the user's own `config_path`. The layering forbids a direct dependency here
/// — `codex-config` already depends on `codex-features` — so the caller, which
/// holds the `ConfigLayerStack`, resolves provenance via `origins()` and
/// `format_config_layer_source` and passes the result in.
///
/// Without this, every unknown key was reported against the user's
/// `config.toml` and advised "check the spelling", even for keys injected by a
/// managed or bundled layer that the user cannot edit — unactionable advice
/// pointing at the wrong file.
pub fn unknown_features_warning_event_with_origins(
    effective_features: Option<&Table>,
    config_path: &str,
    feature_key_origin: impl Fn(&str) -> Option<String>,
) -> Option<Event> {
    let unknown = effective_features?
        .iter()
        .filter(|(key, value)| {
            key.as_str() != MULTI_AGENT_V2_CONFIG_KEY
                && removed_network_proxy_compatibility(key, value) != Some(true)
                && canonical_feature_for_key(key).is_none()
        })
        .map(|(key, _)| key.clone())
        .collect::<BTreeSet<_>>();
    if unknown.is_empty() {
        return None;
    }
    let origins = unknown
        .iter()
        .map(|key| (key.clone(), feature_key_origin(key)))
        .collect::<BTreeMap<_, _>>();
    // Do not point at the user's file when CLI or managed layers set the keys.
    let has_other_origins = origins.values().any(Option::is_some);
    let location = if has_other_origins {
        "the effective configuration"
    } else {
        config_path
    };
    let keys = unknown
        .iter()
        .map(|key| match origins.get(key).and_then(Option::as_deref) {
            Some(origin) => format!("{key} (from {origin})"),
            None if has_other_origins => format!("{key} (from {config_path})"),
            None => key.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ");
    Some(Event {
        id: String::new(),
        msg: EventMsg::Warning(WarningEvent {
            message: format!(
                "Unknown feature keys in {location}: {keys}. These settings have no effect in this build.",
            ),
        }),
    })
}

pub fn unstable_features_warning_event(
    effective_features: Option<&Table>,
    suppress_unstable_features_warning: bool,
    features: &Features,
    config_path: &str,
) -> Option<Event> {
    if suppress_unstable_features_warning {
        return None;
    }

    let table = effective_features?;
    let unstable_feature = |key: &str| {
        feature_for_key(key).filter(|feature| {
            features.enabled(*feature) && matches!(feature.stage(), Stage::UnderDevelopment)
        })
    };
    // No warning is possible unless a resolved unstable feature was explicitly configured.
    // Avoid inspecting any structured payloads on that common no-warning path.
    if !table
        .iter()
        .any(|(key, value)| value.as_bool() != Some(false) && unstable_feature(key).is_some())
    {
        return None;
    }

    // Keep the raw-table API's all-or-nothing behavior for malformed input.
    // Validate typed fields through their existing schema, but don't deserialize
    // the full feature map again or repeat the parser's unknown-feature trace.
    let mut under_development_feature_keys = BTreeSet::new();
    for (key, value) in table {
        let enabled = match key.as_str() {
            MULTI_AGENT_V2_CONFIG_KEY => {
                value.clone().try_into::<MultiAgentV2ConfigToml>().ok()?;
                false
            }
            _ => match classify_feature_entry(key, value) {
                FeatureEntry::Toggle(enabled) => enabled,
                FeatureEntry::IgnoredCompatibility | FeatureEntry::UnknownTable => false,
                FeatureEntry::InvalidRemovedNetworkProxy | FeatureEntry::InvalidToggle => {
                    return None;
                }
            },
        };
        if enabled && let Some(feature) = unstable_feature(key) {
            under_development_feature_keys.insert(feature.key());
        }
    }

    if under_development_feature_keys.is_empty() {
        return None;
    }

    let under_development_feature_keys = under_development_feature_keys
        .into_iter()
        .collect::<Vec<_>>()
        .join(", ");
    let message = format!(
        "Under-development features enabled: {under_development_feature_keys}. Under-development features are incomplete and may behave unpredictably. To suppress this warning, set `suppress_unstable_features_warning = true` in {config_path}."
    );
    Some(Event {
        id: String::new(),
        msg: EventMsg::Warning(WarningEvent { message }),
    })
}
