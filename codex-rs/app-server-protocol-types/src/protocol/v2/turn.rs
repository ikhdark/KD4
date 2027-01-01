//! Turn control requests and turn lifecycle notifications.

mod output_observation;
mod plan_progress;
mod user_input;

use super::AskForApproval;
use super::Turn;
use crate::RequestId;
use codex_experimental_api_macros::ExperimentalApi;
use codex_protocol::config_types::Personality;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::openai_models::ReasoningEffort;
pub use codex_protocol::protocol::SurfacedToolResult;
pub use codex_protocol::protocol::TurnTiming;
use codex_utils_absolute_path::AbsolutePathBuf;
use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;
use std::collections::HashMap;
use std::path::PathBuf;
use ts_rs::TS;
pub use output_observation::ClientOutputObservation;
pub use plan_progress::TurnPlanStep;
pub use plan_progress::TurnPlanStepStatus;
pub use plan_progress::TurnPlanUpdatedNotification;
pub use user_input::ByteRange;
pub use user_input::TextElement;
pub use user_input::UserInput;
pub(super) use user_input::SubmittedUserInput;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub enum TurnStatus {
    Completed,
    Interrupted,
    Failed,
    InProgress,
}

// Turn APIs
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "lowercase")]
#[ts(rename_all = "lowercase")]
#[ts(export_to = "v2/")]
pub enum AdditionalContextKind {
    Untrusted,
    Application,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct AdditionalContextEntry {
    pub value: String,
    pub kind: AdditionalContextKind,
}

#[derive(
    Serialize, Deserialize, Debug, Default, Clone, PartialEq, JsonSchema, TS, ExperimentalApi,
)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnStartParams {
    pub thread_id: String,
    /// Retry identity scoped to this thread. While the receipt is retained,
    /// retrying the same request returns the original turn without starting
    /// another. Reusing the ID with different contents is rejected.
    /// For a new start with a non-null ID, `input` must contain at least one
    /// user item. For a context-only start, omit the ID or set it to null.
    #[ts(optional = nullable)]
    pub client_user_message_id: Option<String>,
    #[ts(as = "Vec<SubmittedUserInput>")]
    pub input: Vec<UserInput>,
    /// Optional metadata to enrich Codex's ResponsesAPI turn metadata.
    ///
    /// Entries are flattened into the JSON string sent as
    /// `client_metadata["x-codex-turn-metadata"]` on ResponsesAPI HTTP and websocket requests.
    ///
    /// They are not sent as top-level ResponsesAPI `client_metadata` keys, and reserved keys
    /// such as `session_id`, `thread_id`, `turn_id`, and `window_id` cannot be overridden.
    #[ts(optional = nullable)]
    pub responsesapi_client_metadata: Option<HashMap<String, String>>,
    /// Optional client-provided context fragments keyed by an opaque source identifier.
    #[ts(optional = nullable)]
    pub additional_context: Option<IndexMap<String, AdditionalContextEntry>>,
    /// Override the local working directory for this and subsequent turns.
    #[ts(optional = nullable)]
    pub cwd: Option<PathBuf>,
    /// Replace the thread's runtime workspace roots for this turn and
    /// subsequent turns. Paths must be absolute.
    #[ts(optional = nullable)]
    pub runtime_workspace_roots: Option<Vec<AbsolutePathBuf>>,
    /// Override the approval policy for this turn and subsequent turns.
    #[ts(optional = nullable)]
    pub approval_policy: Option<AskForApproval>,
    /// Select a named permissions profile id for this turn and subsequent turns.
    #[ts(optional = nullable)]
    pub permissions: Option<String>,
    /// Override the model for this turn and subsequent turns.
    #[ts(optional = nullable)]
    pub model: Option<String>,
    /// Override the service tier for this turn and subsequent turns.
    #[serde(
        default,
        deserialize_with = "crate::protocol::serde_helpers::deserialize_double_option",
        serialize_with = "crate::protocol::serde_helpers::serialize_double_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[ts(optional = nullable)]
    pub service_tier: Option<Option<String>>,
    /// Override the reasoning effort for this turn and subsequent turns.
    #[ts(optional = nullable)]
    pub effort: Option<ReasoningEffort>,
    /// Override the reasoning summary for this turn and subsequent turns.
    #[ts(optional = nullable)]
    pub summary: Option<ReasoningSummary>,
    /// Override the personality for this turn and subsequent turns.
    #[ts(optional = nullable)]
    pub personality: Option<Personality>,
    /// Optional JSON Schema object used to constrain the final assistant message
    /// for this turn. Omit it or set it to null to leave the answer unconstrained.
    #[schemars(with = "Option<HashMap<String, JsonValue>>")]
    #[ts(as = "Option<HashMap<String, JsonValue>>", optional = nullable)]
    pub output_schema: Option<JsonValue>,
    /// Allow an exactly empty completed final answer for this request only.
    /// Defaults to false. Does not waive required work or completion hooks,
    /// and is ignored when an output schema applies. Later accepted input revokes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub allow_no_prose: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnStartResponse {
    pub turn: Turn,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnStartCancelParams {
    pub thread_id: String,
    /// The same connection's original turn/start JSON-RPC ID, including its type.
    /// Do not recycle the ID until the cancellation exchange has also settled.
    pub request_id: RequestId,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub enum TurnStartCancelStatus {
    /// The targeted request lost the dispatch claim and cannot start a turn.
    Cancelled,
    /// No cancellable owner matched. This can also mean dispatch won the race;
    /// use the original request's result to learn the exact turn ID, if any.
    NotMatched,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnStartCancelResponse {
    pub status: TurnStartCancelStatus,
}

#[derive(
    Serialize, Deserialize, Debug, Default, Clone, PartialEq, JsonSchema, TS, ExperimentalApi,
)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnSteerParams {
    pub thread_id: String,
    /// Optional retry identity scoped to this thread and `expectedTurnId`.
    /// While an acceptance receipt is retained, retrying the same steering
    /// contents returns the original turn ID without appending input again.
    /// Reusing the identity with different contents is rejected. Requests
    /// without an identity are not deduplicated.
    #[ts(optional = nullable)]
    pub client_user_message_id: Option<String>,
    /// Select a queued entry instead of directly steering. Requires the
    /// matching expectedRevision and a peer advertising supportsQueuedSteer.
    /// The stored input and additionalContext are authoritative. Supply the
    /// entry's clientUserMessageId (null for an unkeyed entry); success
    /// consumes the entry without a separate delete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub queued_submission_id: Option<String>,
    /// Revision of the selected queued submission. Not valid for direct steering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable, type = "number | null")]
    pub expected_revision: Option<u64>,
    /// New steering requires nonempty input.
    #[schemars(length(min = 1))]
    #[ts(as = "Vec<SubmittedUserInput>")]
    pub input: Vec<UserInput>,
    /// Optional metadata to enrich Codex's ResponsesAPI turn metadata.
    ///
    /// Entries are flattened into the JSON string sent as
    /// `client_metadata["x-codex-turn-metadata"]` on ResponsesAPI HTTP and websocket requests.
    ///
    /// They are not sent as top-level ResponsesAPI `client_metadata` keys, and reserved keys
    /// such as `session_id`, `thread_id`, `turn_id`, and `window_id` cannot be overridden.
    #[ts(optional = nullable)]
    pub responsesapi_client_metadata: Option<HashMap<String, String>>,
    /// Optional client-provided context fragments keyed by an opaque source identifier.
    #[ts(optional = nullable)]
    pub additional_context: Option<IndexMap<String, AdditionalContextEntry>>,
    /// Nonempty turn ID. New steering requires this to match the active turn.
    /// A retry with a retained acceptance receipt can return that turn's ID
    /// even if it is no longer active.
    #[schemars(length(min = 1))]
    pub expected_turn_id: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnSteerResponse {
    pub turn_id: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnActivityReadParams {
    pub thread_id: String,
    pub turn_id: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnActivityReadResponse {
    /// Measured phases through the observation, or null if this turn is no longer active.
    pub activity_timeline: Option<codex_protocol::timing::TurnTimingTimeline>,
    /// Bounded request and tool timings from the same observation, when supported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub operations: Option<codex_protocol::timing::live::LiveTurnOperations>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnCompactParams {
    pub thread_id: String,
    /// Only compact this running turn. Never start or replace a turn.
    #[schemars(length(min = 1))]
    pub expected_turn_id: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnCompactResponse {
    /// The existing turn that accepted the request, not a new turn.
    pub turn_id: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnInterruptParams {
    pub thread_id: String,
    pub turn_id: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnInterruptResponse {}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnStartedNotification {
    pub thread_id: String,
    pub turn: Turn,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnCompletedNotification {
    pub thread_id: String,
    /// A terminal snapshot, never a turn with status `inProgress`.
    #[schemars(schema_with = "completed_turn_schema")]
    pub turn: Turn,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub timing: Option<std::sync::Arc<TurnTiming>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub surfaced_result: Option<SurfacedToolResult>,
}

fn completed_turn_schema(
    generator: &mut schemars::r#gen::SchemaGenerator,
) -> schemars::schema::Schema {
    crate::protocol::serde_helpers::schema_excluding_fields::<Turn>(
        generator,
        [("status", serde_json::json!(TurnStatus::InProgress))],
    )
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
/// Notification that the turn-level unified diff has changed.
/// Contains the latest aggregated diff across all file changes in the turn.
pub struct TurnDiffUpdatedNotification {
    pub thread_id: String,
    pub turn_id: String,
    pub diff: String,
}
