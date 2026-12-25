//! Owns the thread/resume payloads.

use std::collections::HashMap;
use std::path::PathBuf;

use codex_experimental_api_macros::ExperimentalApi;
use codex_protocol::config_types::Personality;
use codex_protocol::models::PermissionProfile;
use codex_protocol::models::ResponseItem;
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
use super::queries::*;
use super::super::ActivePermissionProfile;
use super::super::ApprovalsReviewer;
use super::super::AskForApproval;

// Provider reads tolerate unknown items. An explicit resume request must
// not silently turn an unrecognized history record into a lossy placeholder.
fn deserialize_resume_history<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<ResponseItem>>, D::Error> {
    let items = Option::<Vec<ResponseItem>>::deserialize(deserializer)?;
    if let Some(index) = items.as_ref().and_then(|rows| {
        rows.iter().position(|item| matches!(item, ResponseItem::Other))
    }) {
        return Err(serde::de::Error::custom(format!("history[{index}] has an unsupported item type")));
    }
    Ok(items)
}

#[derive(
    Serialize, Deserialize, Debug, Default, Clone, PartialEq, JsonSchema, TS, ExperimentalApi,
)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
/// Prefer `threadId` to resume a thread from disk. For a cold resume, supplied
/// `history` takes precedence over a nonempty `path`, which takes precedence
/// over `threadId`. An empty path is treated as absent.
///
/// If `threadId` identifies a loaded thread, `history` is rejected and a nonempty
/// `path` must match the active rollout. Rejoining a busy or subscribed thread
/// preserves its configuration: reasserting the active `:danger-full-access`
/// profile is a no-op; other named permissions and conflicting typed overrides
/// are rejected. Stale `approvalPolicy` hints, `config`, and instruction
/// overrides are ignored. An idle, unsubscribed runtime may instead be retired
/// for a cold resume, which applies the overrides.
pub struct ThreadResumeParams {
    pub thread_id: String,

    /// Claim execution of this thread's existing dynamic tools for this live
    /// connection. Only future calls transfer; outstanding calls are not replayed.
    #[experimental("thread/resume.dynamicToolExecutor")]
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dynamic_tool_executor: bool,

    /// [UNSTABLE] FOR CODEX CLOUD - DO NOT USE.
    /// Use this history instead of loading from disk. Not allowed when
    /// `threadId` identifies a loaded thread.
    #[ts(optional = nullable)]
    #[serde(default, deserialize_with = "deserialize_resume_history")]
    pub history: Option<Vec<ResponseItem>>,

    /// [UNSTABLE] Specify the rollout path to resume from.
    /// A nonempty path overrides `threadId` for cold resume. For a loaded
    /// thread it must match the active rollout path.
    #[serde(
        default,
        deserialize_with = "crate::protocol::serde_helpers::deserialize_empty_path_as_none"
    )]
    #[ts(optional = nullable)]
    pub path: Option<PathBuf>,

    /// Configuration overrides for the resumed thread, if any.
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
    /// Named profile id for the resumed thread.
    #[ts(optional = nullable)]
    pub permissions: Option<String>,
    #[ts(optional = nullable)]
    pub config: Option<HashMap<String, serde_json::Value>>,
    #[ts(optional = nullable)]
    pub base_instructions: Option<String>,
    #[ts(optional = nullable)]
    pub developer_instructions: Option<String>,
    #[ts(optional = nullable)]
    pub personality: Option<Personality>,
    /// When true, return only thread metadata and live-resume state without
    /// populating `thread.turns`. This is useful when the client plans to call
    /// `thread/turns/list` immediately after resuming.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exclude_turns: bool,
    /// When present, include a `thread/turns/list` page in the resume response
    /// so clients can bootstrap recent turns without a second request.
    /// Set `excludeTurns: true` to avoid also populating the full `thread.turns` list;
    /// requesting a page does not implicitly exclude that list.
    #[ts(optional = nullable)]
    pub initial_turns_page: Option<ThreadResumeInitialTurnsPageParams>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS, ExperimentalApi)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadResumeResponse {
    pub thread: Thread,
    pub model: String,
    pub model_provider: String,
    pub service_tier: Option<String>,
    pub cwd: AbsolutePathBuf,
    /// Thread-scoped runtime workspace roots used to materialize
    /// `:workspace_roots`.
    #[experimental("thread/resume.runtimeWorkspaceRoots")]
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
    /// `thread/turns/list` page returned when requested by `initialTurnsPage`.
    #[serde(default)]
    #[ts(optional = nullable)]
    pub initial_turns_page: Option<TurnsPage>,
}

impl ThreadResumeResponse {
    /// Parses valid absolute instruction source paths and omits malformed legacy values.
    pub fn instruction_source_path_uris(&self) -> Vec<PathUri> {
        instruction_source_path_uris(&self.instruction_sources)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadResumeInitialTurnsPageParams {
    /// Optional turn page size.
    #[ts(optional = nullable)]
    pub limit: Option<u32>,
    /// Optional turn pagination direction; defaults to descending.
    #[ts(optional = nullable)]
    pub sort_direction: Option<SortDirection>,
    /// How much item detail to include for each returned turn; defaults to summary.
    #[ts(optional = nullable)]
    pub items_view: Option<TurnItemsView>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnsPage {
    pub data: Vec<Turn>,
    pub next_cursor: Option<String>,
    pub backwards_cursor: Option<String>,
}

impl From<ThreadTurnsListResponse> for TurnsPage {
    fn from(response: ThreadTurnsListResponse) -> Self {
        Self {
            data: response.data,
            next_cursor: response.next_cursor,
            backwards_cursor: response.backwards_cursor,
        }
    }
}
