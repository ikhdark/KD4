//! Permission profiles and the names of the built-in ones.

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

/// Reserved identifier for the built-in read-only permission profile.
pub const BUILT_IN_PERMISSION_PROFILE_READ_ONLY: &str = ":read-only";

/// Reserved identifier for the built-in workspace-write permission profile.
pub const BUILT_IN_PERMISSION_PROFILE_WORKSPACE: &str = ":workspace";

/// Reserved identifier for the built-in full-access permission profile.
pub const BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS: &str = ":danger-full-access";

/// Canonical active runtime permissions for a conversation, turn, or command.
#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "snake_case")]
#[ts(tag = "type")]
pub enum PermissionProfile {
    /// Do not apply an outer sandbox.
    Disabled,
    /// Any profile that needs isolation. KD4 has none, so config refuses it.
    #[serde(other)]
    #[schemars(skip)]
    #[ts(skip)]
    Unsupported,
}

/// The name that selected a permission profile.
#[derive(Debug, Clone, Eq, PartialEq, Deserialize, Serialize, JsonSchema, TS)]
pub struct ActivePermissionProfile {
    /// One of the built-in profile names above.
    pub id: String,
}

impl ActivePermissionProfile {
    pub fn new(id: impl Into<String>) -> Self {
        Self { id: id.into() }
    }
}
