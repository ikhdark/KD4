//! Permission requests, grants and overlays that combine network with filesystem access.

mod file_system;
mod named_profiles;
mod policy_amendments;

use super::shared::v2_enum_from_core;
use codex_protocol::models::AdditionalPermissionProfile as CoreAdditionalPermissionProfile;
use codex_protocol::models::FileSystemPermissions as CoreFileSystemPermissions;
use codex_protocol::models::NetworkPermissions as CoreNetworkPermissions;
use codex_protocol::request_permissions::PermissionGrantScope as CorePermissionGrantScope;
use codex_protocol::request_permissions::RequestPermissionProfile as CoreRequestPermissionProfile;
use codex_protocol::request_permissions::UriAdditionalPermissionProfile as CoreUriAdditionalPermissionProfile;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use std::io;
use ts_rs::TS;
pub use file_system::AdditionalFileSystemPermissions;
pub use file_system::FileSystemAccessMode;
pub use file_system::FileSystemPath;
pub use file_system::FileSystemSandboxEntry;
pub use file_system::FileSystemSpecialPath;
pub use named_profiles::ActivePermissionProfile;
pub use named_profiles::PermissionProfileListParams;
pub use named_profiles::PermissionProfileListResponse;
pub use named_profiles::PermissionProfileSummary;
pub use policy_amendments::ExecPolicyAmendment;
pub use policy_amendments::NetworkApprovalContext;
pub use policy_amendments::NetworkApprovalProtocol;
pub use policy_amendments::NetworkPolicyAmendment;
pub use policy_amendments::NetworkPolicyRuleAction;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct AdditionalNetworkPermissions {
    pub enabled: Option<bool>,
}

impl From<CoreNetworkPermissions> for AdditionalNetworkPermissions {
    fn from(value: CoreNetworkPermissions) -> Self {
        Self {
            enabled: value.enabled,
        }
    }
}

impl From<AdditionalNetworkPermissions> for CoreNetworkPermissions {
    fn from(value: AdditionalNetworkPermissions) -> Self {
        Self {
            enabled: value.enabled,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[serde(deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct RequestPermissionProfile {
    pub network: Option<AdditionalNetworkPermissions>,
    pub file_system: Option<AdditionalFileSystemPermissions>,
}

impl From<CoreRequestPermissionProfile> for RequestPermissionProfile {
    fn from(value: CoreRequestPermissionProfile) -> Self {
        Self {
            network: value.network.map(AdditionalNetworkPermissions::from),
            file_system: value.file_system.map(AdditionalFileSystemPermissions::from),
        }
    }
}

impl TryFrom<RequestPermissionProfile> for CoreRequestPermissionProfile {
    type Error = io::Error;

    /// Resolves relative paths against the process working directory. Thread-scoped
    /// callers must use `RequestPermissionProfile::into_core_with_cwd` instead.
    fn try_from(value: RequestPermissionProfile) -> Result<Self, Self::Error> {
        Ok(Self {
            network: value.network.map(CoreNetworkPermissions::from),
            file_system: value
                .file_system
                .map(|permissions| {
                    let cwd = PathUri::from_abs_path(
                        &AbsolutePathBuf::from_absolute_path(std::env::current_dir()?)
                            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?,
                    );
                    permissions.into_core_uri(&cwd)
                })
                .transpose()?,
        })
    }
}

impl RequestPermissionProfile {
    pub fn into_core_with_cwd(self, cwd: &PathUri) -> io::Result<CoreRequestPermissionProfile> {
        Ok(CoreRequestPermissionProfile {
            network: self.network.map(CoreNetworkPermissions::from),
            file_system: self
                .file_system
                .map(|permissions| permissions.into_core_uri(cwd))
                .transpose()?,
        })
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct AdditionalPermissionProfile {
    /// Partial overlay used for per-command permission requests.
    pub network: Option<AdditionalNetworkPermissions>,
    pub file_system: Option<AdditionalFileSystemPermissions>,
}

// TODO(anp): Remove this conversion once core permission paths use PathUri.
impl From<CoreAdditionalPermissionProfile> for AdditionalPermissionProfile {
    fn from(value: CoreAdditionalPermissionProfile) -> Self {
        Self {
            network: value.network.map(AdditionalNetworkPermissions::from),
            file_system: value.file_system.map(AdditionalFileSystemPermissions::from),
        }
    }
}

impl TryFrom<AdditionalPermissionProfile> for CoreAdditionalPermissionProfile {
    type Error = io::Error;

    fn try_from(value: AdditionalPermissionProfile) -> Result<Self, Self::Error> {
        Ok(Self {
            network: value.network.map(CoreNetworkPermissions::from),
            file_system: value
                .file_system
                .map(CoreFileSystemPermissions::<AbsolutePathBuf>::try_from)
                .transpose()?,
        })
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct GrantedPermissionProfile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub network: Option<AdditionalNetworkPermissions>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub file_system: Option<AdditionalFileSystemPermissions>,
}

impl TryFrom<GrantedPermissionProfile> for CoreAdditionalPermissionProfile {
    type Error = io::Error;

    fn try_from(value: GrantedPermissionProfile) -> Result<Self, Self::Error> {
        Self::try_from(AdditionalPermissionProfile {
            network: value.network,
            file_system: value.file_system,
        })
    }
}

impl GrantedPermissionProfile {
    pub fn into_core_with_cwd(
        self,
        cwd: &PathUri,
    ) -> io::Result<CoreUriAdditionalPermissionProfile> {
        Ok(CoreUriAdditionalPermissionProfile {
            network: self.network.map(CoreNetworkPermissions::from),
            file_system: self
                .file_system
                .map(|permissions| permissions.into_core_uri(cwd))
                .transpose()?,
        })
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct PermissionsRequestApprovalParams {
    pub thread_id: String,
    pub turn_id: String,
    pub item_id: String,
    /// Unix timestamp (in milliseconds) when this approval request started.
    #[ts(type = "number")]
    pub started_at_ms: i64,
    /// Absolute local working directory for this permission request.
    pub cwd: AbsolutePathBuf,
    /// The same local working directory as a file URI.
    pub cwd_uri: PathUri,
    pub reason: Option<String>,
    pub permissions: RequestPermissionProfile,
}

v2_enum_from_core!(
    #[derive(Default)]
    pub enum PermissionGrantScope from CorePermissionGrantScope {
        #[default]
        Turn,
        Session
    }
);

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct PermissionsRequestApprovalResponse {
    pub permissions: GrantedPermissionProfile,
    /// Omission grants permissions for this turn only.
    #[serde(default)]
    #[ts(as = "Option<PermissionGrantScope>", optional)]
    pub scope: PermissionGrantScope,
}
