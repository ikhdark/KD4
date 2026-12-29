//! Centralized feature flags and metadata.
//!
//! This crate defines the feature registry plus the logic used to resolve an
//! effective feature set from config-like inputs.

mod effective_features;
mod feature_configs;
mod features_toml;
mod warnings;

pub use feature_configs::MultiAgentV2ConfigToml;
pub use warnings::FeatureOrigin;
pub use warnings::unknown_features_warning;
pub use effective_features::Features;
pub use feature_configs::MULTI_AGENT_V2_DEFAULT_MAX_CONCURRENT_THREADS_PER_SESSION;
pub use feature_configs::MULTI_AGENT_V2_MIN_CONCURRENT_THREADS_PER_SESSION;
pub use features_toml::FeaturesToml;
pub use features_toml::MULTI_AGENT_V2_CONFIG_KEY;
pub use features_toml::rejected_feature_key;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

/// Identifies which side of the app-server boundary consumes a feature flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeatureConsumer {
    /// The Rust runtime reads the flag to select behavior.
    Runtime,
    /// A client reads the flag; Rust may transport or constrain it but must not
    /// use it to select runtime behavior.
    Client,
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

    fn info(self) -> FeatureSpec {
        feature_info(self)
    }
}

/// Returns the feature registered for a configuration key.
pub fn feature_for_key(key: &str) -> Option<Feature> {
    FEATURES
        .iter()
        .find(|spec| spec.key == key)
        .map(|spec| spec.id)
}

/// Single, easy-to-read registry of all feature definitions.
#[derive(Debug, Clone, Copy)]
pub struct FeatureSpec {
    pub id: Feature,
    pub key: &'static str,
    pub default_enabled: bool,
    pub consumer: FeatureConsumer,
}

macro_rules! define_features {
    ($(
        FeatureSpec {
            id: Feature::$id:ident,
            key: $key:expr,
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
                default_enabled: $default_enabled,
                consumer: define_features!(@consumer $($consumer)?),
            }),*
        ];

        fn feature_info(feature: Feature) -> FeatureSpec {
            match feature {
                $(Feature::$id => FeatureSpec {
                    id: Feature::$id,
                    key: $key,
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
    FeatureSpec {
        id: Feature::InAppChat,
        key: "in_app_chat",
        default_enabled: true,
        consumer: FeatureConsumer::Client,
    },
    FeatureSpec {
        id: Feature::InAppDictation,
        key: "in_app_dictation",
        default_enabled: true,
        consumer: FeatureConsumer::Client,
    },
    FeatureSpec {
        id: Feature::InAppLocalAutomation,
        key: "in_app_local_automation",
        default_enabled: true,
        consumer: FeatureConsumer::Client,
    },
    FeatureSpec {
        id: Feature::InAppUpdates,
        key: "in_app_updates",
        default_enabled: true,
        consumer: FeatureConsumer::Client,
    },
    FeatureSpec {
        id: Feature::InAppBrowser,
        key: "in_app_browser",
        default_enabled: true,
        consumer: FeatureConsumer::Client,
    },
    FeatureSpec {
        id: Feature::BrowserUse,
        key: "browser_use",
        default_enabled: true,
        consumer: FeatureConsumer::Client,
    },
    FeatureSpec {
        id: Feature::BrowserUseFullCdpAccess,
        key: "browser_use_full_cdp_access",
        default_enabled: true,
        consumer: FeatureConsumer::Client,
    },
    FeatureSpec {
        id: Feature::BrowserUseExternal,
        key: "browser_use_external",
        default_enabled: true,
        consumer: FeatureConsumer::Client,
    },
    FeatureSpec {
        id: Feature::ComputerUse,
        key: "computer_use",
        default_enabled: true,
        consumer: FeatureConsumer::Client,
    },
    FeatureSpec {
        id: Feature::AuthElicitation,
        key: "auth_elicitation",
        default_enabled: true,
    },
    FeatureSpec {
        id: Feature::Personality,
        key: "personality",
        default_enabled: true,
    },
    FeatureSpec {
        id: Feature::FastMode,
        key: "fast_mode",
        default_enabled: true,
    },
}
