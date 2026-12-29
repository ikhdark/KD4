//! Defines a thread's settings as they travel on the wire.

use codex_utils_absolute_path::AbsolutePathBuf;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

use crate::config_types::Personality;
use crate::config_types::ReasoningSummary as ReasoningSummaryConfig;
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

    /// Updated workspace roots.
    pub workspace_roots: Option<Vec<AbsolutePathBuf>>,

    /// Updated command approval policy.
    pub approval_policy: Option<AskForApproval>,

    /// Name of the updated permission profile.
    pub active_permission_profile: Option<ActivePermissionProfile>,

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
pub struct ThreadSettingsSnapshot {
    pub model: String,
    pub model_provider_id: String,
    pub service_tier: Option<String>,
    /// Outer `None` means that the snapshot does not say; an inner `None`
    /// records an explicit effective clear.
    #[serde(
        default,
        deserialize_with = "deserialize_present_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[ts(optional)]
    pub developer_instructions: Option<Option<String>>,
    pub approval_policy: AskForApproval,
    pub permission_profile: PermissionProfile,
    pub active_permission_profile: Option<ActivePermissionProfile>,
    pub workspace_roots: Vec<AbsolutePathBuf>,
    /// Host-native working directory used for future turns.
    #[serde(deserialize_with = "deserialize_native_cwd")]
    pub cwd: AbsolutePathBuf,
    pub reasoning_effort: Option<ReasoningEffortConfig>,
    pub reasoning_summary: Option<ReasoningSummaryConfig>,
    pub personality: Option<Personality>,
}
