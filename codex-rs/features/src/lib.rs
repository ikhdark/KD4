//! Centralized feature flags and metadata.
//!
//! This crate defines the feature registry plus the logic used to resolve an
//! effective feature set from config-like inputs.

mod background_terminal_limits;
mod effective_features;
mod feature_configs;
mod features_toml;
mod warnings;

pub use feature_configs::MultiAgentV2ConfigToml;
pub use warnings::unknown_features_warning_event_with_origins;
pub use warnings::unstable_features_warning_event;
pub use background_terminal_limits::DEFAULT_MAX_BACKGROUND_TERMINAL_TIMEOUT_MS;
pub use background_terminal_limits::MIN_EMPTY_YIELD_TIME_MS;
pub use effective_features::Features;
pub use feature_configs::MULTI_AGENT_DEFAULT_WAIT_TIMEOUT_MS;
pub use feature_configs::MULTI_AGENT_MAX_WAIT_TIMEOUT_MS;
pub use feature_configs::MULTI_AGENT_MIN_WAIT_TIMEOUT_MS;
pub use feature_configs::MULTI_AGENT_V2_DEFAULT_MAX_CONCURRENT_THREADS_PER_SESSION;
pub use feature_configs::MULTI_AGENT_V2_MIN_CONCURRENT_THREADS_PER_SESSION;
pub use features_toml::FeaturesToml;
pub use features_toml::MULTI_AGENT_V2_CONFIG_KEY;
pub use features_toml::is_ignored_compatibility_feature;
pub use features_toml::rejected_feature_key;
use features_toml::FeatureEntry;
use features_toml::classify_feature_entry;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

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
    pub fn experimental_menu_description(self) -> Option<&'static str> {
        match self {
            Stage::Experimental {
                menu_description, ..
            } => Some(menu_description),
            Stage::UnderDevelopment | Stage::Stable | Stage::Deprecated | Stage::Internal => None,
        }
    }
}

/// Unique features toggled via configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Feature {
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
    /// Enable personality selection for model requests.
    Personality,
    /// Enable Fast mode selection for model requests.
    FastMode,
}

impl Feature {
    pub fn key(self) -> &'static str {
        self.info().key
    }

    pub fn stage(self) -> Stage {
        self.info().stage
    }

    fn info(self) -> FeatureSpec {
        feature_info(self)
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
    user_settable_feature_for_key(key)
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
