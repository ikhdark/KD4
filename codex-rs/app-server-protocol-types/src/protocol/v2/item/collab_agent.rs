//! Owns the state of collaborating agents shown in thread items.

use codex_protocol::items::CollabAgentTool as CoreCollabAgentTool;
use codex_protocol::items::CollabAgentToolCallStatus as CoreCollabAgentToolCallStatus;
use codex_protocol::protocol::AgentStatus as CoreAgentStatus;
use codex_protocol::protocol::SubAgentActivityKind as CoreSubAgentActivityKind;
use codex_protocol::protocol::SurfacedToolResult;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

use super::super::shared::v2_enum_from_core;

v2_enum_from_core! {
    project;
    #[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
    #[serde(rename_all = "camelCase")]
    #[ts(export_to = "v2/")]
    pub enum CollabAgentTool from CoreCollabAgentTool {
        SpawnAgent,
        SendInput,
        ResumeAgent,
        Wait,
        CloseAgent,
    }
}

v2_enum_from_core! {
    project;
    #[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
    #[serde(rename_all = "camelCase")]
    #[ts(export_to = "v2/")]
    pub enum CollabAgentToolCallStatus from CoreCollabAgentToolCallStatus {
        InProgress,
        Completed,
        Failed,
    }
}

v2_enum_from_core! {
    project;
    #[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
    #[serde(rename_all = "camelCase")]
    #[ts(export_to = "v2/")]
    pub enum SubAgentActivityKind from CoreSubAgentActivityKind {
        Started,
        Interacted,
        Interrupted,
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub enum CollabAgentStatus {
    PendingInit,
    Running,
    Interrupted,
    Completed,
    Errored,
    Shutdown,
    NotFound,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct CollabAgentState {
    /// Execution scheduling cause, independent of lifecycle and task acceptance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub stop_cause: Option<codex_protocol::protocol::TurnExecutionStopCause>,
    pub status: CollabAgentStatus,
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub surfaced_result: Option<SurfacedToolResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub last_agent_message: Option<String>,
}

impl From<CoreAgentStatus> for CollabAgentState {
    fn from(value: CoreAgentStatus) -> Self {
        match value {
            CoreAgentStatus::Stopped {
                last_agent_message,
                stop_cause,
            } => Self {
                stop_cause: Some(stop_cause),
                status: CollabAgentStatus::Completed,
                message: last_agent_message.clone(),
                surfaced_result: None,
                last_agent_message,
            },
            CoreAgentStatus::PendingInit => Self {
                stop_cause: None,
                status: CollabAgentStatus::PendingInit,
                message: None,
                surfaced_result: None,
                last_agent_message: None,
            },
            CoreAgentStatus::Running => Self {
                stop_cause: None,
                status: CollabAgentStatus::Running,
                message: None,
                surfaced_result: None,
                last_agent_message: None,
            },
            CoreAgentStatus::Interrupted => Self {
                stop_cause: None,
                status: CollabAgentStatus::Interrupted,
                message: None,
                surfaced_result: None,
                last_agent_message: None,
            },
            CoreAgentStatus::Completed(message) => {
                let last_agent_message = message.clone();
                Self {
                    status: CollabAgentStatus::Completed,
                    message,
                    surfaced_result: None,
                    stop_cause: None,
                    last_agent_message,
                }
            }
            CoreAgentStatus::CompletedWithSurface {
                last_agent_message,
                surfaced_result,
            } => {
                let message = last_agent_message.clone();
                Self {
                    status: CollabAgentStatus::Completed,
                    message,
                    surfaced_result: Some(surfaced_result),
                    stop_cause: None,
                    last_agent_message,
                }
            }
            CoreAgentStatus::Errored(message) => Self {
                stop_cause: None,
                status: CollabAgentStatus::Errored,
                message: Some(message),
                surfaced_result: None,
                last_agent_message: None,
            },
            CoreAgentStatus::Shutdown => Self {
                stop_cause: None,
                status: CollabAgentStatus::Shutdown,
                message: None,
                surfaced_result: None,
                last_agent_message: None,
            },
            CoreAgentStatus::NotFound => Self {
                stop_cause: None,
                status: CollabAgentStatus::NotFound,
                message: None,
                surfaced_result: None,
                last_agent_message: None,
            },
        }
    }
}
