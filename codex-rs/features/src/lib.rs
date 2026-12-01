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
pub use feature_configs::CodeModeConfigToml;
pub use feature_configs::MultiAgentV2ConfigToml;
use feature_configs::RemovedAppsMcpPathOverrideConfigToml;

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
    // Stable.
    /// Enable KD4 turn execution controls and command preflight.
    /// Other independently controlled or fixed fork differences remain separate.
    Kd4Runtime,
    /// Enable the default shell tool.
    ShellTool,
    /// Enable Claude-style lifecycle hooks loaded from hooks.json files.
    CodexHooks,
    /// Store CLI auth in the encrypted local secrets backend when keyring storage is selected.
    SecretAuthStorage,

    // Experimental
    /// Enable JavaScript code mode.
    CodeMode,
    /// Run code mode cells in the standalone `codex-code-mode-host` process.
    /// Without it, code mode is unavailable: `code_mode` turns use direct tools
    /// and `code_mode_only` turns fail closed.
    CodeModeHost,
    /// Use the single unified PTY-backed exec tool.
    UnifiedExec,
    /// Stream structured progress while apply_patch input is being generated.
    ApplyPatchStreamingEvents,
    /// Legacy key for per-command additional permissions; KD4 has no sandbox and ignores it.
    ExecPermissionApprovals,
    /// Legacy key for the removed request_permissions tool; KD4 has no sandbox and ignores it.
    RequestPermissionsTool,
    /// Experimental shell snapshotting.
    ShellSnapshot,
    /// Allow turns to start while selected executors are still starting.
    DeferredExecutor,
    /// Persist intermediate reasoning, plan, tool progress, and phase events in rollouts.
    RolloutActivity,
    /// Compress cold local thread-store rollout files.
    LocalThreadStoreCompression,
    /// Compress request bodies (zstd) when sending streaming requests to codex-backend.
    EnableRequestCompression,
    /// Respect host system proxy settings for Codex-owned network clients.
    RespectSystemProxy,
    /// Enable collab tools.
    Collab,
    /// Enable task-path-based multi-agent routing.
    MultiAgentV2,
    /// Managed permission to run CSV fanout jobs.
    SpawnCsv,
    /// Enable apps.
    Apps,
    /// Enable discoverable tool suggestions for apps.
    ToolSuggest,
    /// Enable plugins.
    Plugins,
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
    /// Enable the PS-backed remote plugin catalog.
    RemotePlugin,
    /// Enable remote plugin sharing flows.
    PluginSharing,
    /// Enable extension-backed image generation.
    ImageGeneration,
    /// Allow prompting and installing missing MCP dependencies.
    SkillMcpDependencyInstall,
    /// Allow request_user_input in Default collaboration mode.
    DefaultModeRequestUserInput,
    /// Route MCP tool approval prompts through the MCP elicitation request path.
    ToolCallMcpElicitation,
    /// Prompt Codex Apps connector auth failures through MCP URL elicitations.
    AuthElicitation,
    /// Enable personality selection in the TUI.
    Personality,
    /// Enable Fast mode selection in the TUI and request layer.
    FastMode,
    /// Use Agent Identity for ChatGPT-authenticated sessions.
    UseAgentIdentity,

    // Internal-only features retained after removal from user configuration.
    /// Legacy Windows sandbox selection; accepted for compatibility, never enforced.
    WindowsSandbox,
    /// Legacy elevated Windows sandbox selection; accepted for compatibility, never enforced.
    WindowsSandboxElevated,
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

    pub fn apps_enabled_for_auth(&self, has_chatgpt_auth: bool) -> bool {
        self.enabled(Feature::Apps) && has_chatgpt_auth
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
        feature @ (Feature::Kd4Runtime
        | Feature::CodeMode
        | Feature::CodeModeHost
        | Feature::Collab
        | Feature::MultiAgentV2
        | Feature::SpawnCsv
        | Feature::DeferredExecutor
        | Feature::ApplyPatchStreamingEvents
        | Feature::ToolSuggest
        | Feature::ImageGeneration
        | Feature::DefaultModeRequestUserInput) => Some(feature),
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

/// Deserializable features table for TOML.
#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, JsonSchema)]
pub struct FeaturesToml {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_mode: Option<FeatureToml<CodeModeConfigToml>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multi_agent_v2: Option<FeatureToml<MultiAgentV2ConfigToml>>,
    #[serde(default, rename = "apps_mcp_path_override", skip_serializing)]
    #[schemars(skip)]
    removed_apps_mcp_path_override: Option<FeatureToml<RemovedAppsMcpPathOverrideConfigToml>>,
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
    /// Removes compatibility-only inputs that no longer affect runtime
    /// behavior or belong in newly materialized config.
    pub fn clear_removed_compatibility_entries(&mut self) {
        self.removed_apps_mcp_path_override = None;
        for key in [
            "apps_mcp_path_override",
            "direct_runtime",
            "current_time_reminder",
            "web_search",
            "web_search_request",
            "web_search_cached",
            "prevent_idle_sleep",
            "non_prefixed_mcp_tool_names",
            "terminal_visualization_instructions",
        ] {
            self.entries.remove(key);
        }
        self.entries.retain(|key, enabled| {
            !*enabled
                || !feature_requirement_for_key(key)
                    .is_some_and(|feature| matches!(feature.stage(), Stage::Internal))
        });
        match self.code_mode.as_mut() {
            Some(FeatureToml::Enabled(true)) => self.code_mode = None,
            Some(FeatureToml::Config(config)) if config.enabled == Some(true) => {
                config.enabled = None;
            }
            _ => {}
        }
        match self.multi_agent_v2.as_mut() {
            Some(FeatureToml::Enabled(true)) => self.multi_agent_v2 = None,
            Some(FeatureToml::Config(config)) if config.enabled == Some(true) => {
                config.enabled = None;
            }
            _ => {}
        }
    }

    pub fn entries(&self) -> BTreeMap<String, bool> {
        let mut entries = self.entries.clone();
        entries.extend(
            self.typed_entries()
                .map(|(key, enabled)| (key.to_owned(), enabled)),
        );
        entries
    }

    fn typed_entries(&self) -> impl Iterator<Item = (&'static str, bool)> {
        // Keep these in key order for the merged iterator below.
        [
            (
                Feature::CodeMode.key(),
                self.code_mode.as_ref().and_then(FeatureToml::enabled),
            ),
            (
                Feature::MultiAgentV2.key(),
                self.multi_agent_v2.as_ref().and_then(FeatureToml::enabled),
            ),
        ]
        .into_iter()
        .filter_map(|(key, enabled)| enabled.map(|enabled| (key, enabled)))
    }

    fn iter_entries(&self) -> impl Iterator<Item = (&str, bool)> {
        let mut entries = self.entries.iter().peekable();
        let mut typed = self.typed_entries().peekable();
        // Preserve the owned map's key order and typed-toggle precedence.
        std::iter::from_fn(move || match (entries.peek(), typed.peek()) {
            (Some((key, _)), Some((typed_key, _))) if key.as_str() >= *typed_key => {
                if key.as_str() == *typed_key {
                    entries.next();
                }
                typed.next()
            }
            (Some(_), _) => entries
                .next()
                .map(|(key, enabled)| (key.as_str(), *enabled)),
            (None, _) => typed.next(),
        })
    }

    pub fn materialize_resolved_enabled(&mut self, features: &Features) {
        self.clear_removed_compatibility_entries();
        let Self {
            code_mode,
            multi_agent_v2,
            removed_apps_mcp_path_override: _,
            entries,
        } = self;
        for spec in FEATURES {
            let enabled = features.enabled(spec.id);
            if matches!(spec.stage, Stage::Internal)
                && (enabled || feature_requirement_for_key(spec.key).is_none())
            {
                entries.remove(spec.key);
                if spec.id == Feature::CodeMode {
                    match code_mode.as_mut() {
                        Some(FeatureToml::Config(config)) => config.enabled = None,
                        Some(FeatureToml::Enabled(_)) => *code_mode = None,
                        None => {}
                    }
                } else if spec.id == Feature::MultiAgentV2 {
                    match multi_agent_v2.as_mut() {
                        Some(FeatureToml::Config(config)) => config.enabled = None,
                        Some(FeatureToml::Enabled(_)) => *multi_agent_v2 = None,
                        None => {}
                    }
                }
                continue;
            }
            if spec.id == Feature::CodeMode {
                entries.remove(spec.key);
                materialize_resolved_feature_enabled(code_mode, enabled);
            } else if spec.id == Feature::MultiAgentV2 {
                entries.remove(spec.key);
                materialize_resolved_feature_enabled(multi_agent_v2, enabled);
            } else {
                entries.insert(spec.key.to_string(), enabled);
            }
        }
    }
}

fn materialize_resolved_feature_enabled<T: FeatureConfig>(
    feature: &mut Option<FeatureToml<T>>,
    enabled: bool,
) {
    match feature {
        Some(feature) => feature.set_enabled(enabled),
        None => *feature = Some(FeatureToml::Enabled(enabled)),
    }
}

impl From<BTreeMap<String, bool>> for FeaturesToml {
    fn from(mut entries: BTreeMap<String, bool>) -> Self {
        Self {
            code_mode: entries
                .remove(Feature::CodeMode.key())
                .map(FeatureToml::Enabled),
            multi_agent_v2: entries
                .remove(Feature::MultiAgentV2.key())
                .map(FeatureToml::Enabled),
            removed_apps_mcp_path_override: entries
                .remove("apps_mcp_path_override")
                .map(FeatureToml::Enabled),
            entries,
        }
    }
}

// To be used for features that need more configuration than just enabled/disabled and
// require a custom config struct under `[features]`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema)]
#[serde(untagged)]
pub enum FeatureToml<T> {
    Enabled(bool),
    Config(T),
}

impl<T: FeatureConfig> FeatureToml<T> {
    pub fn enabled(&self) -> Option<bool> {
        match self {
            Self::Enabled(enabled) => Some(*enabled),
            Self::Config(config) => config.enabled(),
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        match self {
            Self::Enabled(value) => *value = enabled,
            Self::Config(config) => config.set_enabled(enabled),
        }
    }
}

// A trait to be implemented by custom feature config structs when defining a feature that needs more configuration than
// just enabled/disabled.
pub trait FeatureConfig {
    fn enabled(&self) -> Option<bool>;
    fn set_enabled(&mut self, enabled: bool);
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
        id: Feature::Kd4Runtime,
        key: "kd4_runtime",
        stage: Stage::Internal,
        default_enabled: true,
    },
    FeatureSpec {
        id: Feature::ShellTool,
        key: "shell_tool",
        stage: Stage::Stable,
        default_enabled: true,
    },
    FeatureSpec {
        id: Feature::SecretAuthStorage,
        key: "secret_auth_storage",
        stage: Stage::Stable,
        default_enabled: true,
    },
    FeatureSpec {
        id: Feature::UnifiedExec,
        key: "unified_exec",
        stage: Stage::Stable,
        default_enabled: true,
    },
    FeatureSpec {
        id: Feature::ShellSnapshot,
        key: "shell_snapshot",
        stage: Stage::Stable,
        default_enabled: true,
    },
    FeatureSpec {
        id: Feature::DeferredExecutor,
        key: "deferred_executor",
        stage: Stage::Internal,
        default_enabled: true,
    },
    FeatureSpec {
        id: Feature::CodeMode,
        key: "code_mode",
        stage: Stage::Internal,
        default_enabled: true,
    },
    FeatureSpec {
        id: Feature::CodeModeHost,
        key: "code_mode_host",
        stage: Stage::Internal,
        default_enabled: true,
    },
    FeatureSpec {
        id: Feature::RolloutActivity,
        key: "rollout_activity",
        stage: Stage::UnderDevelopment,
        default_enabled: true,
    },
    FeatureSpec {
        id: Feature::LocalThreadStoreCompression,
        key: "local_thread_store_compression",
        stage: Stage::Stable,
        default_enabled: true,
    },
    FeatureSpec {
        id: Feature::ApplyPatchStreamingEvents,
        key: "apply_patch_streaming_events",
        stage: Stage::Internal,
        default_enabled: true,
    },
    FeatureSpec {
        id: Feature::ExecPermissionApprovals,
        key: "exec_permission_approvals",
        stage: Stage::Stable,
        default_enabled: true,
    },
    FeatureSpec {
        id: Feature::CodexHooks,
        key: "hooks",
        stage: Stage::Stable,
        default_enabled: true,
    },
    FeatureSpec {
        id: Feature::RequestPermissionsTool,
        key: "request_permissions_tool",
        stage: Stage::Stable,
        default_enabled: true,
    },
    FeatureSpec {
        id: Feature::WindowsSandbox,
        key: "experimental_windows_sandbox",
        stage: Stage::Internal,
        default_enabled: false,
    },
    FeatureSpec {
        id: Feature::WindowsSandboxElevated,
        key: "elevated_windows_sandbox",
        stage: Stage::Internal,
        default_enabled: false,
    },
    FeatureSpec {
        id: Feature::EnableRequestCompression,
        key: "enable_request_compression",
        stage: Stage::Stable,
        default_enabled: true,
    },
    FeatureSpec {
        id: Feature::RespectSystemProxy,
        key: "respect_system_proxy",
        stage: Stage::UnderDevelopment,
        default_enabled: false,
    },
    FeatureSpec {
        id: Feature::Collab,
        key: "multi_agent",
        stage: Stage::Internal,
        default_enabled: true,
    },
    FeatureSpec {
        id: Feature::MultiAgentV2,
        key: "multi_agent_v2",
        stage: Stage::Internal,
        default_enabled: true,
    },
    FeatureSpec {
        id: Feature::SpawnCsv,
        key: "enable_fanout",
        stage: Stage::Internal,
        default_enabled: true,
    },
    FeatureSpec {
        id: Feature::Apps,
        key: "apps",
        stage: Stage::Stable,
        default_enabled: true,
    },
    FeatureSpec {
        id: Feature::ToolSuggest,
        key: "tool_suggest",
        stage: Stage::Internal,
        default_enabled: true,
    },
    FeatureSpec {
        id: Feature::Plugins,
        key: "plugins",
        stage: Stage::Stable,
        default_enabled: true,
    },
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
        id: Feature::RemotePlugin,
        key: "remote_plugin",
        stage: Stage::Stable,
        default_enabled: true,
    },
    FeatureSpec {
        id: Feature::PluginSharing,
        key: "plugin_sharing",
        stage: Stage::Stable,
        default_enabled: true,
    },
    FeatureSpec {
        id: Feature::ImageGeneration,
        key: "image_generation",
        stage: Stage::Internal,
        default_enabled: true,
    },
    FeatureSpec {
        id: Feature::SkillMcpDependencyInstall,
        key: "skill_mcp_dependency_install",
        stage: Stage::Stable,
        default_enabled: true,
    },
    FeatureSpec {
        id: Feature::DefaultModeRequestUserInput,
        key: "default_mode_request_user_input",
        stage: Stage::Internal,
        default_enabled: true,
    },
    FeatureSpec {
        id: Feature::ToolCallMcpElicitation,
        key: "tool_call_mcp_elicitation",
        stage: Stage::Stable,
        default_enabled: true,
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
    FeatureSpec {
        id: Feature::UseAgentIdentity,
        key: "use_agent_identity",
        stage: Stage::UnderDevelopment,
        default_enabled: false,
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
        // Desktop still sends this compatibility-only key. Like an accepted
        // network_proxy setting, it is not an actionable configuration warning.
        .filter(|(key, value)| {
            key.as_str() != "apps_mcp_path_override"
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
    // Classify only migrations established by this registry. Never guess a
    // replacement from spelling similarity or silently change user settings.
    let compatibility = unknown.iter().map(|key| {
        let removed = matches!(key.as_str(), "memories" | "memory_tool" | "auto_review"
            | "guardian_approval" | "artifact" | "enable_mcp_apps" | "realtime_conversation"
            | "analytics_plan_history" | "token_budget" | "context_management"
            | "direct_runtime" | "current_time_reminder"
            | "web_search" | "web_search_request" | "web_search_cached"
            | "prevent_idle_sleep" | "non_prefixed_mcp_tool_names"
            | "terminal_visualization_instructions" | "concurrent_reasoning_summaries"
            | "enable_fanout" | "standalone_web_search" | "code_mode_only" | "runtime_metrics");
        let origin = origins.get(key).and_then(Option::as_deref);
        serde_json::json!({
            "key": key,
            "classification": if removed { "removed" } else { "unknown" },
            "source": origin.unwrap_or(config_path),
            "suggested_action": if removed {
                    "review removal of this inactive setting".to_string()
                } else if let Some(origin) = origin {
                    // The user cannot edit this layer, so do not advise a spelling fix.
                    format!("set by {origin}; contact that configuration's owner")
                } else {
                    "check the configuration owner and spelling; no automatic migration is known"
                        .to_string()
                },
            "applied": false,
        })
    }).collect::<Vec<_>>();
    // Name the layer each key came from, so the warning points at something the
    // reader can actually change.
    let keys = unknown
        .iter()
        .map(|key| match origins.get(key).and_then(Option::as_deref) {
            Some(origin) => format!("{key} (from {origin})"),
            None => key.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ");
    Some(Event {
        id: String::new(),
        msg: EventMsg::Warning(WarningEvent {
            message: format!(
                "Unknown feature keys in {config_path}: {keys}. These settings have no effect in this build. Compatibility preview (no settings changed): {}",
                serde_json::Value::Array(compatibility),
            ),
        }),
    })
}

fn warning_typed_toggle<T: FeatureConfig + serde::de::DeserializeOwned>(
    value: &toml::Value,
) -> Option<bool> {
    match value {
        toml::Value::Boolean(enabled) => Some(*enabled),
        value => {
            let config = value.clone().try_into::<FeatureToml<T>>().ok()?;
            Some(config.enabled().unwrap_or_default())
        }
    }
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
            "code_mode" => warning_typed_toggle::<CodeModeConfigToml>(value)?,
            "multi_agent_v2" => warning_typed_toggle::<MultiAgentV2ConfigToml>(value)?,
            "apps_mcp_path_override" => {
                if !matches!(value, toml::Value::Boolean(_)) {
                    value
                        .clone()
                        .try_into::<FeatureToml<RemovedAppsMcpPathOverrideConfigToml>>()
                        .ok()?;
                }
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
