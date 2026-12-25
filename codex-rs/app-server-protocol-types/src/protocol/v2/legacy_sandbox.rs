//! Owns the legacy sandbox vocabulary kept for clients that predate permission profiles.

use codex_protocol::config_types::SandboxMode as CoreSandboxMode;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

use crate::protocol::v2::shared::v2_enum_from_core;
use codex_protocol::models::PermissionProfile;
use codex_utils_absolute_path::AbsolutePathBuf;

v2_enum_from_core! {
    project;
    #[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
    #[serde(rename_all = "kebab-case")]
    #[ts(rename_all = "kebab-case", export_to = "v2/")]
    pub enum SandboxMode from CoreSandboxMode {
        ReadOnly,
        WorkspaceWrite,
        DangerFullAccess,
    }
}

/// Output-only compatibility view. The permission profile remains authoritative.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub enum LegacySandboxPolicy {
    DangerFullAccess,
    #[serde(rename_all = "camelCase")]
    #[ts(rename_all = "camelCase")]
    ReadOnly { network_access: bool },
    #[serde(rename_all = "camelCase")]
    #[ts(rename_all = "camelCase")]
    ExternalSandbox { network_access: codex_protocol::protocol::NetworkAccess },
    #[serde(rename_all = "camelCase")]
    #[ts(rename_all = "camelCase")]
    WorkspaceWrite {
        writable_roots: Vec<AbsolutePathBuf>,
        network_access: bool,
        exclude_tmpdir_env_var: bool,
    },
}

impl LegacySandboxPolicy {
    pub fn for_remote(profile: &PermissionProfile, cwd: &AbsolutePathBuf) -> Self {
        use codex_protocol::protocol::SandboxPolicy;

        match profile.to_legacy_sandbox_policy(cwd.as_path()) {
            Ok(SandboxPolicy::DangerFullAccess) => Self::DangerFullAccess,
            Ok(SandboxPolicy::ReadOnly { network_access }) => Self::ReadOnly { network_access },
            Ok(SandboxPolicy::ExternalSandbox { network_access }) => {
                Self::ExternalSandbox { network_access }
            }
            Ok(SandboxPolicy::WorkspaceWrite {
                writable_roots,
                network_access,
                exclude_tmpdir_env_var,
            }) => Self::WorkspaceWrite {
                writable_roots,
                network_access,
                exclude_tmpdir_env_var,
            },
            // A custom profile may have no exact legacy representation.
            Err(_) => Self::ReadOnly { network_access: false },
        }
    }
}
