//! Owns the command action, status or source shown in a command item.

use codex_protocol::items::CommandExecutionStatus as CoreCommandExecutionStatus;
use codex_protocol::protocol::ExecCommandSource as CoreExecCommandSource;
use codex_protocol::protocol::ExecCommandStatus as CoreExecCommandStatus;
use codex_utils_path_uri::ApiPathString;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

use super::super::shared::v2_enum_from_core;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "camelCase")]
#[ts(tag = "type")]
#[ts(export_to = "v2/")]
pub enum CommandAction {
    Read {
        command: String,
        name: String,
        /// Absolute path in the executor's native path convention, not the host's.
        path: ApiPathString,
    },
    ListFiles {
        command: String,
        path: Option<String>,
    },
    Search {
        command: String,
        query: Option<String>,
        path: Option<String>,
    },
    Unknown {
        command: String,
    },
}

v2_enum_from_core! {
    project;
    #[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
    #[serde(rename_all = "camelCase")]
    #[ts(export_to = "v2/")]
    pub enum CommandExecutionStatus from CoreCommandExecutionStatus {
        InProgress,
        Completed,
        Failed,
        Declined,
    }
}

impl From<CoreExecCommandStatus> for CommandExecutionStatus {
    fn from(value: CoreExecCommandStatus) -> Self {
        Self::from(CoreCommandExecutionStatus::from(value))
    }
}

impl From<&CoreExecCommandStatus> for CommandExecutionStatus {
    fn from(value: &CoreExecCommandStatus) -> Self {
        Self::from(value.clone())
    }
}

v2_enum_from_core! {
    pub enum CommandExecutionSource from CoreExecCommandSource {
        UserShell,
        UnifiedExecStartup,
    }
}
