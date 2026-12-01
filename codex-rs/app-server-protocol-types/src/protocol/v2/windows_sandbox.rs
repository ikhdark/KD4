use std::num::NonZeroUsize;

use super::shared::v2_enum_from_core;
use codex_protocol::config_types::WindowsSandboxSetupMode as CoreWindowsSandboxSetupMode;
use codex_protocol::models::PermissionProfile;
use codex_protocol::permissions::FileSystemPath;
use codex_protocol::permissions::NetworkSandboxPolicy;
use codex_utils_absolute_path::AbsolutePathBuf;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct WindowsWorldWritableWarningNotification {
    pub sample_paths: Vec<String>,
    pub extra_count: usize,
    pub failed_scan: bool,
}

v2_enum_from_core! {
    rename_all = "camelCase";
    export_to = "v2/";
    pub enum WindowsSandboxSetupMode from CoreWindowsSandboxSetupMode {
        Elevated,
        Unelevated,
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub enum WindowsSandboxReadiness {
    Ready,
    NotConfigured,
    UpdateRequired,
    Unsupported,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct WindowsSandboxSetupStartParams {
    pub mode: WindowsSandboxSetupMode,
    #[ts(optional = nullable)]
    pub cwd: Option<AbsolutePathBuf>,
    /// Optional named profile. Cannot be combined with a non-null inline profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub permission_profile_id: Option<String>,
    /// Optional inline profile. Cannot be combined with a non-null profile ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<WindowsSandboxSetupPermissionProfile>")]
    #[ts(optional)]
    pub permission_profile: Option<PermissionProfile>,
}

// Input-only views keep the accepted legacy spelling out of output schemas.
// Serde still decodes the core profile and serializes only canonical values.
#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WindowsSandboxSetupPermissionProfile {
    Managed {
        file_system: WindowsSandboxSetupFileSystemPermissions,
        network: NetworkSandboxPolicy,
    },
    Disabled,
    External {
        network: NetworkSandboxPolicy,
    },
}

#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WindowsSandboxSetupFileSystemPermissions {
    Restricted {
        entries: Vec<WindowsSandboxSetupFileSystemEntry>,
        glob_scan_max_depth: Option<NonZeroUsize>,
    },
    Unrestricted,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
struct WindowsSandboxSetupFileSystemEntry {
    path: FileSystemPath,
    access: WindowsSandboxSetupFileSystemAccess,
}

#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(rename_all = "lowercase")]
enum WindowsSandboxSetupFileSystemAccess {
    Read,
    Write,
    Deny,
    /// Legacy input alias, decoded as deny.
    None,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct WindowsSandboxSetupStartResponse {
    /// KD4 does not provision a sandbox; it reports false with no completion notification.
    pub started: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct WindowsSandboxReadinessResponse {
    pub status: WindowsSandboxReadiness,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct WindowsSandboxGrantReadRootParams {
    pub path: AbsolutePathBuf,
    #[ts(optional = nullable)]
    pub cwd: Option<AbsolutePathBuf>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct WindowsSandboxGrantReadRootResponse {
    pub path: AbsolutePathBuf,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
/// Legacy completion shape. KD4 compatibility setup requests do not start
/// a provisioning task or emit this notification.
pub struct WindowsSandboxSetupCompletedNotification {
    pub mode: WindowsSandboxSetupMode,
    pub success: bool,
    pub error: Option<String>,
}
