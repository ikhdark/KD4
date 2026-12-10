//! Centralized feature flags and metadata.
//!
//! This crate defines the feature registry plus the logic used to resolve an
//! effective feature set from config-like inputs.

use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::WarningEvent;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use toml::Table;

/// Minimum configurable ceiling for background write_stdin waits.
pub const MIN_EMPTY_YIELD_TIME_MS: u64 = 5_000;
/// Default maximum background terminal wait.
pub const DEFAULT_MAX_BACKGROUND_TERMINAL_TIMEOUT_MS: u64 = 300_000;

/// Minimum supported per-session thread cap for multi-agent v2.
pub const MULTI_AGENT_V2_MIN_CONCURRENT_THREADS_PER_SESSION: usize = 1;
/// Default per-session thread cap for multi-agent v2, including the root agent.
pub const MULTI_AGENT_V2_DEFAULT_MAX_CONCURRENT_THREADS_PER_SESSION: usize = 3;
/// Minimum supported wait timeout for multi-agent tools.
pub const MULTI_AGENT_MIN_WAIT_TIMEOUT_MS: i64 = 60_000;
/// Maximum supported wait timeout for multi-agent tools.
pub const MULTI_AGENT_MAX_WAIT_TIMEOUT_MS: i64 = 60 * 60 * 1000;
/// Default wait timeout for multi-agent tools.
pub const MULTI_AGENT_DEFAULT_WAIT_TIMEOUT_MS: i64 = MULTI_AGENT_MIN_WAIT_TIMEOUT_MS;

mod feature_configs;
pub use feature_configs::MultiAgentV2ConfigToml;

/// High-level lifecycle stage for a feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    /// Features that are still under development, not ready for external use
    UnderDevelopment,
    /// Experimental features made available to users through the `/experimental` menu
    Experimental {
        name: &'static str,
        menu_description: &'static str,
        announcement: &'static str,
    },
    /// Stable features. The feature flag is kept for ad-hoc enabling/disabling
    Stable,
    /// Deprecated feature that should not be used anymore.
    Deprecated,
    /// Internal runtime state that is not accepted from user configuration.
    Internal,
}

/// Identifies which side of the app-server boundary consumes a feature flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum FeatureConsumer {
    /// The Rust runtime reads the flag to select behavior.
    Runtime,
    /// A client reads the flag; Rust may transport or constrain it but must not
    /// use it to select runtime behavior.
    Client,
}

impl Stage {
    pub fn experimental_menu_name(self) -> Option<&'static str> {
        match self {
            Stage::Experimental { name, .. } => Some(name),
            Stage::UnderDevelopment | Stage::Stable | Stage::Deprecated | Stage::Internal => None,
        }
    }

    pub fn experimental_menu_description(self) -> Option<&'static str> {
        match self {
            Stage::Experimental {
                menu_description, ..
            } => Some(menu_description),
            Stage::UnderDevelopment | Stage::Stable | Stage::Deprecated | Stage::Internal => None,
        }
    }

    pub fn experimental_announcement(self) -> Option<&'static str> {
        match self {
            Stage::Experimental {
                announcement: "", ..
            } => None,
            Stage::Experimental { announcement, .. } => Some(announcement),
            Stage::UnderDevelopment | Stage::Stable | Stage::Deprecated | Stage::Internal => None,
        }
    }
}

/// Unique features toggled via configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Feature {
    // Experimental
    /// Allow the in-app chat pane in desktop apps.
    ///
    /// Requirements-only gate: this should be set from requirements, not user config.
    InAppChat,
    /// Allow in-app dictation in desktop apps.
    ///
    /// Requirements-only gate: this should be set from requirements, not user config.
    InAppDictation,
    /// Allow desktop apps to run local automations.
    ///
    /// Requirements-only gate: this should be set from requirements, not user config.
    InAppLocalAutomation,
    /// Allow desktop apps to perform in-app updates.
    ///
    /// Requirements-only gate: this should be set from requirements, not user config.
    InAppUpdates,
    /// Allow the in-app browser pane in desktop apps.
    ///
    /// Requirements-only gate: this should be set from requirements, not user config.
    InAppBrowser,
    /// Allow Browser Use agent integration in desktop apps.
    ///
    /// Requirements-only gate: this should be set from requirements, not user config.
    BrowserUse,
    /// Allow Browser Use integration to access the full Chrome DevTools Protocol surface.
    ///
    /// Requirements-only gate: this should be set from requirements, not user config.
    BrowserUseFullCdpAccess,
    /// Allow Browser Use integration with external browsers.
    ///
    /// Requirements-only gate: this should be set from requirements, not user config.
    BrowserUseExternal,
    /// Allow Codex Computer Use.
    ///
    /// Requirements-only gate: this should be set from requirements, not user config.
    ComputerUse,
    /// Prompt Codex Apps connector auth failures through MCP URL elicitations.
    AuthElicitation,
    /// Enable personality selection in the TUI.
    Personality,
    /// Enable Fast mode selection in the TUI and request layer.
    FastMode,

    // Internal-only features retained after removal from user configuration.
}

impl Feature {
    pub fn key(self) -> &'static str {
        self.info().key
    }

    pub fn stage(self) -> Stage {
        self.info().stage
    }

    pub fn default_enabled(self) -> bool {
        self.info().default_enabled
    }

    pub fn consumer(self) -> FeatureConsumer {
        self.info().consumer
    }

    fn info(self) -> FeatureSpec {
        feature_info(self)
    }
}

/// Holds the effective set of enabled features.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Features {
    enabled: u128,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct FeatureConfigSource<'a> {
    pub features: Option<&'a FeaturesToml>,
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

    /// Apply a table of key -> bool toggles (e.g. from TOML).
    pub fn apply_map(&mut self, m: &BTreeMap<String, bool>) {
        self.apply_entries(m.iter().map(|(key, enabled)| (key.as_str(), *enabled)));
    }

    fn apply_entries<'a>(&mut self, entries: impl IntoIterator<Item = (&'a str, bool)>) {
        for (key, enabled) in entries {
            match canonical_feature_for_key(key) {
                Some(feature) if matches!(feature.stage(), Stage::Internal) => {
                    tracing::warn!("internal feature key cannot be set in user config: {key}");
                }
                Some(feature) => {
                    self.set_enabled(feature, enabled);
                }
                None => {
                    tracing::warn!("unknown feature key in config: {key}");
                }
            }
        }
    }

    pub fn from_sources(
        base: FeatureConfigSource<'_>,
        profile: FeatureConfigSource<'_>,
    ) -> Self {
        let mut features = Features::with_defaults();

        for source in [base, profile] {
            if let Some(feature_entries) = source.features {
                features.apply_toml(feature_entries);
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

/// Returns the feature registered for a canonical key, including internal-only keys.
///
/// Use [`user_settable_feature_for_key`] when validating user configuration.
pub fn feature_for_key(key: &str) -> Option<Feature> {
    canonical_feature_for_key(key)
}

pub fn canonical_feature_for_key(key: &str) -> Option<Feature> {
    FEATURES
        .iter()
        .find(|spec| spec.key == key)
        .map(|spec| spec.id)
}

/// Canonical feature keys that may be changed by current user-facing APIs.
///
/// Internal-only features are not advertised or written into new configuration.
pub fn user_settable_feature_for_key(key: &str) -> Option<Feature> {
    canonical_feature_for_key(key).filter(|feature| !matches!(feature.stage(), Stage::Internal))
}

/// Resolves a feature key accepted by managed feature requirements.
pub fn feature_requirement_for_key(key: &str) -> Option<Feature> {
    match canonical_feature_for_key(key)? {
        feature if !matches!(feature.stage(), Stage::Internal) => Some(feature),
        _ => None,
    }
}

/// Feature definitions exposed by current catalogs and listing commands.
pub fn user_settable_features() -> impl Iterator<Item = &'static FeatureSpec> {
    FEATURES
        .iter()
        .filter(|spec| !matches!(spec.stage, Stage::Internal))
}

/// Returns `true` if the provided string matches a known feature toggle key.
pub fn is_known_feature_key(key: &str) -> bool {
    user_settable_feature_for_key(key).is_some()
}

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
fn removed_network_proxy_compatibility(key: &str, value: &toml::Value) -> Option<bool> {
    (key == "network_proxy").then(|| value.as_bool() == Some(false))
}

enum FeatureEntry {
    Toggle(bool),
    IgnoredCompatibility,
    UnknownTable,
    InvalidRemovedNetworkProxy,
    InvalidToggle,
}

fn classify_feature_entry(key: &str, value: &toml::Value) -> FeatureEntry {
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
                tracing::warn!("unknown feature key in config: {key}");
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

impl Features {
    fn apply_toml(&mut self, features: &FeaturesToml) {
        self.apply_entries(features.iter_entries());
    }
}

impl FeaturesToml {
    /// Keep only values that the current registry can resolve.
    pub fn retain_supported_entries(&mut self) {
        self.entries
            .retain(|key, _| feature_requirement_for_key(key).is_some());
    }

    pub fn entries(&self) -> BTreeMap<String, bool> {
        self.entries.clone()
    }

    fn iter_entries(&self) -> impl Iterator<Item = (&str, bool)> {
        self.entries.iter().map(|(key, enabled)| (key.as_str(), *enabled))
    }

    pub fn materialize_resolved_enabled(&mut self, features: &Features) {
        self.retain_supported_entries();
        for spec in FEATURES {
            let enabled = features.enabled(spec.id);
            if matches!(spec.stage, Stage::Internal)
                && (enabled || feature_requirement_for_key(spec.key).is_none())
            {
                self.entries.remove(spec.key);
            } else {
                self.entries.insert(spec.key.to_string(), enabled);
            }
        }
    }
}

impl From<BTreeMap<String, bool>> for FeaturesToml {
    fn from(entries: BTreeMap<String, bool>) -> Self {
        Self { multi_agent_v2: None, entries }
    }
}

/// Single, easy-to-read registry of all feature definitions.
#[derive(Debug, Clone, Copy)]
pub struct FeatureSpec {
    pub id: Feature,
    pub key: &'static str,
    pub stage: Stage,
    pub default_enabled: bool,
    pub consumer: FeatureConsumer,
}

/// Stable machine-readable projection of the authoritative feature registry.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FeatureRegistryEntry {
    pub key: &'static str,
    pub default_enabled: bool,
    pub consumer: FeatureConsumer,
}

pub fn feature_registry_entries() -> Vec<FeatureRegistryEntry> {
    FEATURES
        .iter()
        .map(|spec| FeatureRegistryEntry {
            key: spec.key,
            default_enabled: spec.default_enabled,
            consumer: spec.consumer,
        })
        .collect()
}

macro_rules! define_features {
    ($(
        FeatureSpec {
            id: Feature::$id:ident,
            key: $key:expr,
            stage: $stage:expr,
            default_enabled: $default_enabled:expr,
            $(consumer: $consumer:expr,)?
        }
    ),* $(,)?) => {
        // The exhaustive feature_info match below ensures every enum variant is
        // registered, so adding a variant beyond the bitset capacity fails to build.
        const _: () = { $(assert!((Feature::$id as u32) < u128::BITS);)* };

        pub const FEATURES: &[FeatureSpec] = &[
            $(FeatureSpec {
                id: Feature::$id,
                key: $key,
                stage: $stage,
                default_enabled: $default_enabled,
                consumer: define_features!(@consumer $($consumer)?),
            }),*
        ];

        fn feature_info(feature: Feature) -> FeatureSpec {
            match feature {
                $(Feature::$id => FeatureSpec {
                    id: Feature::$id,
                    key: $key,
                    stage: $stage,
                    default_enabled: $default_enabled,
                    consumer: define_features!(@consumer $($consumer)?),
                }),*
            }
        }
    };

    (@consumer $consumer:expr) => { $consumer };
    (@consumer) => { FeatureConsumer::Runtime };
}

define_features! {
    // Stable features.
    FeatureSpec {
        id: Feature::InAppChat,
        key: "in_app_chat",
        stage: Stage::Stable,
        default_enabled: true,
        consumer: FeatureConsumer::Client,
    },
    FeatureSpec {
        id: Feature::InAppDictation,
        key: "in_app_dictation",
        stage: Stage::Stable,
        default_enabled: true,
        consumer: FeatureConsumer::Client,
    },
    FeatureSpec {
        id: Feature::InAppLocalAutomation,
        key: "in_app_local_automation",
        stage: Stage::Stable,
        default_enabled: true,
        consumer: FeatureConsumer::Client,
    },
    FeatureSpec {
        id: Feature::InAppUpdates,
        key: "in_app_updates",
        stage: Stage::Stable,
        default_enabled: true,
        consumer: FeatureConsumer::Client,
    },
    FeatureSpec {
        id: Feature::InAppBrowser,
        key: "in_app_browser",
        stage: Stage::Stable,
        default_enabled: true,
        consumer: FeatureConsumer::Client,
    },
    FeatureSpec {
        id: Feature::BrowserUse,
        key: "browser_use",
        stage: Stage::Stable,
        default_enabled: true,
        consumer: FeatureConsumer::Client,
    },
    FeatureSpec {
        id: Feature::BrowserUseFullCdpAccess,
        key: "browser_use_full_cdp_access",
        stage: Stage::Stable,
        default_enabled: true,
        consumer: FeatureConsumer::Client,
    },
    FeatureSpec {
        id: Feature::BrowserUseExternal,
        key: "browser_use_external",
        stage: Stage::Stable,
        default_enabled: true,
        consumer: FeatureConsumer::Client,
    },
    FeatureSpec {
        id: Feature::ComputerUse,
        key: "computer_use",
        stage: Stage::Stable,
        default_enabled: true,
        consumer: FeatureConsumer::Client,
    },
    FeatureSpec {
        id: Feature::AuthElicitation,
        key: "auth_elicitation",
        stage: Stage::Stable,
        default_enabled: true,
    },
    FeatureSpec {
        id: Feature::Personality,
        key: "personality",
        stage: Stage::Stable,
        default_enabled: true,
    },
    FeatureSpec {
        id: Feature::FastMode,
        key: "fast_mode",
        stage: Stage::Stable,
        default_enabled: true,
    },

}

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
