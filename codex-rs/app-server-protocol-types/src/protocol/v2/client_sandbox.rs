//! The sandbox words clients send and read next to permission profiles.

use codex_protocol::config_types::SandboxMode as CoreSandboxMode;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

use crate::protocol::v2::shared::v2_enum_from_core;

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

/// What clients show of the permission profile.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "camelCase")]
#[schemars(rename = "LegacySandboxPolicy")]
#[ts(export_to = "v2/", rename = "LegacySandboxPolicy")]
pub enum ClientSandboxPolicy {
    DangerFullAccess,
}
