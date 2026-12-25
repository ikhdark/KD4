//! Owns the thread/fork payloads.

use std::collections::HashMap;
use std::path::PathBuf;

use codex_experimental_api_macros::ExperimentalApi;
use codex_protocol::models::PermissionProfile;
use codex_protocol::openai_models::ReasoningEffort;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::LegacyAppPathString;
use codex_utils_path_uri::PathUri;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

use crate::protocol::v2::legacy_sandbox::LegacySandboxPolicy;
use super::history::*;
use super::instruction_source_path_uris;
use super::super::ActivePermissionProfile;
use super::super::ApprovalsReviewer;
use super::super::AskForApproval;

#[derive(
    Serialize, Deserialize, Debug, Default, Clone, PartialEq, JsonSchema, TS, ExperimentalApi,
)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
/// Fork a persisted thread by `threadId` (preferred) or rollout `path`.
/// A nonempty path overrides `threadId`. An empty path is treated as absent.
pub struct ThreadForkParams {
    pub thread_id: String,

    /// Optional last turn id to fork through, inclusive.
    ///
    /// The turn must remain in history after rollbacks and have persisted start
    /// and terminal boundaries, with no other turn starting between them.
    /// Later turns are omitted.
    #[ts(optional = nullable)]
    pub last_turn_id: Option<String>,

    /// [UNSTABLE] Specify the rollout path to fork from.
    /// Only a nonempty path overrides `threadId`.
    #[serde(
        default,
        deserialize_with = "crate::protocol::serde_helpers::deserialize_empty_path_as_none"
    )]
    #[ts(optional = nullable)]
    pub path: Option<PathBuf>,

    /// Configuration overrides for the forked thread, if any.
    #[ts(optional = nullable)]
    pub model: Option<String>,
    #[serde(
        default,
        deserialize_with = "crate::protocol::serde_helpers::deserialize_double_option",
        serialize_with = "crate::protocol::serde_helpers::serialize_double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[ts(optional = nullable)]
    pub service_tier: Option<Option<String>>,
    #[ts(optional = nullable)]
    pub cwd: Option<String>,
    /// Replace the thread's runtime workspace roots. Paths must be absolute.
    #[ts(optional = nullable)]
    pub runtime_workspace_roots: Option<Vec<AbsolutePathBuf>>,
    #[ts(optional = nullable)]
    pub approval_policy: Option<AskForApproval>,
    /// Named profile id for the forked thread.
    #[ts(optional = nullable)]
    pub permissions: Option<String>,
    #[ts(optional = nullable)]
    pub config: Option<HashMap<String, serde_json::Value>>,
    #[ts(optional = nullable)]
    pub base_instructions: Option<String>,
    #[ts(optional = nullable)]
    pub developer_instructions: Option<String>,
    /// Optional client-supplied analytics source classification for this forked thread.
    #[ts(optional = nullable)]
    pub thread_source: Option<ThreadSource>,
    /// When true, return only thread metadata and live fork state without
    /// populating `thread.turns`. This is useful when the client plans to call
    /// `thread/turns/list` immediately after forking.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exclude_turns: bool,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS, ExperimentalApi)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadForkResponse {
    pub thread: Thread,
    pub model: String,
    pub model_provider: String,
    pub service_tier: Option<String>,
    pub cwd: AbsolutePathBuf,
    /// Thread-scoped runtime workspace roots used to materialize
    /// `:workspace_roots`.
    #[experimental("thread/fork.runtimeWorkspaceRoots")]
    #[serde(default)]
    pub runtime_workspace_roots: Vec<AbsolutePathBuf>,
    /// Environment-native paths to instruction source files currently loaded for this thread.
    #[serde(default)]
    pub instruction_sources: Vec<LegacyAppPathString>,
    #[experimental(nested)]
    pub approval_policy: AskForApproval,
    /// Reviewer currently used for approval requests on this thread.
    #[serde(default)]
    pub approvals_reviewer: ApprovalsReviewer,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub sandbox: Option<LegacySandboxPolicy>,
    /// Effective permission profile. KD4 rejects profiles requiring sandbox isolation.
    pub permission_profile: PermissionProfile,
    /// Named or implicit built-in profile that produced the active
    /// permissions, when known.
    #[serde(default)]
    pub active_permission_profile: Option<ActivePermissionProfile>,
    pub reasoning_effort: Option<ReasoningEffort>,
}

impl ThreadForkResponse {
    /// Parses valid absolute instruction source paths and omits malformed legacy values.
    pub fn instruction_source_path_uris(&self) -> Vec<PathUri> {
        instruction_source_path_uris(&self.instruction_sources)
    }
}
