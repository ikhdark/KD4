//! Defines a thread's settings as they travel on the wire.

use codex_utils_absolute_path::AbsolutePathBuf;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

use crate::config_types::Personality;
use crate::config_types::ReasoningSummary as ReasoningSummaryConfig;
use crate::config_types::WindowsSandboxLevel;
use crate::models::ActivePermissionProfile;
use crate::models::PermissionProfile;
use crate::openai_models::ReasoningEffort as ReasoningEffortConfig;
use super::approval_policy::AskForApproval;
use super::super::deserialize_native_cwd;
use super::super::deserialize_present_option;

/// Persistent thread-settings overrides that can be applied before user input or
/// on their own.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ThreadSettingsOverrides {
    /// One-shot, host-resolved project command. Never part of persisted settings.
    pub open_remote_project: bool,

    /// Updated host-native working directory for this thread.
    pub cwd: Option<AbsolutePathBuf>,

    /// Updated runtime workspace roots used to materialize symbolic
    /// `:workspace_roots` filesystem permissions.
    pub workspace_roots: Option<Vec<AbsolutePathBuf>>,

    /// Updated profile-defined workspace roots for status summaries and
    /// per-turn config reconstruction.
    pub profile_workspace_roots: Option<Vec<AbsolutePathBuf>>,

    /// Updated command approval policy.
    pub approval_policy: Option<AskForApproval>,

    /// Updated permissions profile for tool calls.
    pub permission_profile: Option<PermissionProfile>,

    /// Named or built-in profile that produced `permission_profile`, if the
    /// update selected a profile rather than supplying raw permissions.
    pub active_permission_profile: Option<ActivePermissionProfile>,

    /// Legacy Windows sandbox setting; does not enable isolation in KD4.
    pub windows_sandbox_level: Option<WindowsSandboxLevel>,

    /// Updated model slug. When set, the model info is derived automatically.
    pub model: Option<String>,

    /// Updated reasoning effort (honored only for reasoning-capable models).
    ///
    /// Use `Some(Some(_))` to set a specific effort, `Some(None)` to clear the
    /// effort, or `None` to leave the existing value unchanged.
    pub effort: Option<Option<ReasoningEffortConfig>>,

    /// Updated reasoning summary preference (honored only for reasoning-capable models).
    pub summary: Option<ReasoningSummaryConfig>,

    /// Updated service tier preference for future turns.
    ///
    /// Use `Some(Some(_))` to set a specific tier, `Some(None)` to clear the
    /// preference, or `None` to leave the existing value unchanged.
    pub service_tier: Option<Option<String>>,

    /// Updated personality preference.
    pub personality: Option<Personality>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, TS)]
pub struct ThreadSettingsAppliedEvent {
    pub thread_settings: ThreadSettingsSnapshot,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct ThreadSettingsSnapshot {
    pub model: String,
    pub model_provider_id: String,
    /// Outer `None` means an older snapshot did not supply this field; an
    /// inner `None` records an explicit effective clear.
    #[serde(
        default,
        deserialize_with = "deserialize_present_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[ts(optional)]
    pub service_tier: Option<Option<String>>,
    /// Outer `None` means an older snapshot did not supply this field; an
    /// inner `None` records an explicit effective clear.
    #[serde(
        default,
        deserialize_with = "deserialize_present_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[ts(optional)]
    pub developer_instructions: Option<Option<String>>,
    pub approval_policy: AskForApproval,
    pub permission_profile: PermissionProfile,
    #[serde(
        default,
        deserialize_with = "deserialize_present_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[ts(optional)]
    pub active_permission_profile: Option<Option<ActivePermissionProfile>>,
    /// Runtime workspace roots used to materialize symbolic workspace permissions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub workspace_roots: Option<Vec<AbsolutePathBuf>>,
    /// Workspace roots declared by the active permission profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub profile_workspace_roots: Option<Vec<AbsolutePathBuf>>,
    /// Compatibility Windows sandbox setting, not an isolation guarantee.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub windows_sandbox_level: Option<WindowsSandboxLevel>,
    /// Host-native working directory used for future turns.
    #[serde(deserialize_with = "deserialize_native_cwd")]
    pub cwd: AbsolutePathBuf,
    #[serde(
        default,
        deserialize_with = "deserialize_present_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[ts(optional)]
    pub reasoning_effort: Option<Option<ReasoningEffortConfig>>,
    #[serde(
        default,
        deserialize_with = "deserialize_present_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[ts(optional)]
    pub reasoning_summary: Option<Option<ReasoningSummaryConfig>>,
    #[serde(
        default,
        deserialize_with = "deserialize_present_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[ts(optional)]
    pub personality: Option<Option<Personality>>,
}
