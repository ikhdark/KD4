use super::AskForApproval;
use super::shared::v2_enum_from_core;
use super::Turn;
use crate::RequestId;
use codex_experimental_api_macros::ExperimentalApi;
use codex_protocol::config_types::Personality;
use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::models::ImageDetail;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::plan_tool::PlanItemArg as CorePlanItemArg;
use codex_protocol::plan_tool::StepStatus as CorePlanStepStatus;
pub use codex_protocol::protocol::SurfacedToolResult;
pub use codex_protocol::protocol::TurnTiming;
use codex_protocol::user_input::ByteRange as CoreByteRange;
use codex_protocol::user_input::TextElement as CoreTextElement;
use codex_protocol::user_input::UserInput as CoreUserInput;
use codex_utils_absolute_path::AbsolutePathBuf;
use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;
use std::collections::HashMap;
use std::path::PathBuf;
use ts_rs::TS;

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

// Keep timestamps exact in clients that parse JSON integers as JavaScript Numbers.
const MAX_CLIENT_OUTPUT_TIMESTAMP_NS: u64 = (1_u64 << 53) - 1;

/// One frontend-owned output occurrence, measured entirely on its own clock.
/// Timestamps are elapsed nanoseconds from a frontend monotonic origin (not
/// Unix epoch time), with a maximum of 2^53 - 1 to preserve JavaScript precision.
/// Use one origin per clientClockId. Before the offset exceeds that limit,
/// start a new clock ID and origin for new observations; an observation must
/// not mix timestamps from two origins.
/// Revision is a content-free revision ID or digest, never output text. An
/// acknowledgement for a coalesced-away revision must not be reported as paint.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[ts(export_to = "v2/")]
pub struct ClientOutputObservation {
    pub observation_id: String,
    pub client_clock_id: String,
    pub thread_id: String,
    pub turn_id: String,
    pub output_id: String,
    pub revision: String,
    #[schemars(range(max = "MAX_CLIENT_OUTPUT_TIMESTAMP_NS"))]
    pub received_at_ns: u64,
    #[schemars(range(max = "MAX_CLIENT_OUTPUT_TIMESTAMP_NS"))]
    pub dequeued_at_ns: Option<u64>,
    #[schemars(range(max = "MAX_CLIENT_OUTPUT_TIMESTAMP_NS"))]
    pub scheduled_at_ns: Option<u64>,
    #[schemars(range(max = "MAX_CLIENT_OUTPUT_TIMESTAMP_NS"))]
    pub painted_at_ns: Option<u64>,
    pub displayed_thread_id: Option<String>,
    pub ui_id: Option<String>,
    pub active_sessions: Option<u32>,
}

impl ClientOutputObservation {
    /// Bound content-free identifiers and check only client-local ordering.
    /// Receipt of this payload never grants thread access or mutates runtime.
    pub fn valid(&self) -> bool {
        let text = |value: &str| value.len() <= 256 && !value.trim().is_empty();
        if ![&self.observation_id, &self.client_clock_id, &self.thread_id,
            &self.turn_id, &self.output_id, &self.revision].into_iter().all(|s| text(s))
            || self.displayed_thread_id.as_deref().is_some_and(|s| !text(s))
            || self.ui_id.as_deref().is_some_and(|s| !text(s)) {
            return false;
        }
        let mut previous = self.received_at_ns;
        for endpoint in [self.dequeued_at_ns, self.scheduled_at_ns, self.painted_at_ns]
            .into_iter().flatten() {
            if endpoint < previous { return false; }
            previous = endpoint;
        }
        previous <= MAX_CLIENT_OUTPUT_TIMESTAMP_NS
            && (self.painted_at_ns.is_none() || self.displayed_thread_id.is_some())
    }
}

// User input types
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ByteRange {
    pub start: usize,
    pub end: usize,
}

impl From<CoreByteRange> for ByteRange {
    fn from(value: CoreByteRange) -> Self {
        Self {
            start: value.start,
            end: value.end,
        }
    }
}

impl From<ByteRange> for CoreByteRange {
    fn from(value: ByteRange) -> Self {
        Self {
            start: value.start,
            end: value.end,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TextElement {
    /// Byte range in the parent `text` buffer that this element occupies.
    pub byte_range: ByteRange,
    /// Optional human-readable placeholder for the element, displayed in the UI.
    placeholder: Option<String>,
}

impl TextElement {
    pub fn new(byte_range: ByteRange, placeholder: Option<String>) -> Self {
        Self {
            byte_range,
            placeholder,
        }
    }

    pub fn set_placeholder(&mut self, placeholder: Option<String>) {
        self.placeholder = placeholder;
    }

    pub fn placeholder(&self) -> Option<&str> {
        self.placeholder.as_deref()
    }
}

impl From<CoreTextElement> for TextElement {
    fn from(value: CoreTextElement) -> Self {
        let (byte_range, placeholder) = value._into_parts_for_conversion_only();
        Self::new(byte_range.into(), placeholder)
    }
}

impl From<TextElement> for CoreTextElement {
    fn from(value: TextElement) -> Self {
        Self::new(value.byte_range.into(), value.placeholder)
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(tag = "type", rename_all = "camelCase")]
#[ts(tag = "type")]
#[ts(export_to = "v2/")]
pub enum UserInput {
    Text {
        text: String,
        /// UI-defined spans within `text` used to render or persist special elements.
        #[serde(default)]
        text_elements: Vec<TextElement>,
    },
    Image {
        #[serde(default)]
        #[ts(optional = nullable)]
        detail: Option<ImageDetail>,
        url: String,
    },
    LocalImage {
        #[serde(default)]
        #[ts(optional = nullable)]
        detail: Option<ImageDetail>,
        path: PathBuf,
    },
    LocalPath {
        path: PathBuf,
        content: String,
    },
    Mention {
        name: String,
        path: String,
    },
}

// Requests accept omitted spans and placeholders. Keep the fully materialized
// UserInput and TextElement types for returned messages and queue snapshots.
#[derive(TS)]
#[ts(export_to = "v2/", tag = "type", rename_all = "camelCase")]
#[allow(dead_code)]
pub(super) enum SubmittedUserInput {
    Text {
        text: String,
        #[ts(optional)]
        text_elements: Option<Vec<SubmittedTextElement>>,
    },
    #[ts(untagged)]
    Canonical(UserInput),
}

#[derive(TS)]
#[ts(export_to = "v2/", rename_all = "camelCase")]
#[allow(dead_code)]
pub(super) struct SubmittedTextElement {
    byte_range: ByteRange,
    #[ts(optional = nullable)]
    placeholder: Option<String>,
}

impl UserInput {
    /// Project captured local paths to a text variant understood by upstream history clients.
    /// Request conversion remains lossless so model-side attachment budgets still apply.
    pub(crate) fn from_core_for_history(value: CoreUserInput) -> Self {
        match value {
            CoreUserInput::LocalPath { path, content } => Self::Text {
                text: format!("{}\n\n{content}", path.display()),
                text_elements: Vec::new(),
            },
            value => Self::from(value),
        }
    }

    pub fn into_core(self) -> CoreUserInput {
        match self {
            UserInput::Text {
                text,
                text_elements,
            } => CoreUserInput::Text {
                text,
                text_elements: text_elements.into_iter().map(Into::into).collect(),
            },
            UserInput::Image { url, detail } => CoreUserInput::Image {
                image_url: url,
                detail,
            },
            UserInput::LocalImage { path, detail } => CoreUserInput::LocalImage { path, detail },
            UserInput::LocalPath { path, content } => CoreUserInput::LocalPath { path, content },
            UserInput::Mention { name, path } => CoreUserInput::Mention { name, path },
        }
    }
}

impl From<CoreUserInput> for UserInput {
    fn from(value: CoreUserInput) -> Self {
        match value {
            CoreUserInput::Text {
                text,
                text_elements,
            } => UserInput::Text {
                text,
                text_elements: text_elements.into_iter().map(Into::into).collect(),
            },
            CoreUserInput::Image { image_url, detail } => UserInput::Image {
                url: image_url,
                detail,
            },
            CoreUserInput::LocalImage { path, detail } => UserInput::LocalImage { path, detail },
            CoreUserInput::LocalPath { path, content } => UserInput::LocalPath { path, content },
            CoreUserInput::Mention { name, path } => UserInput::Mention { name, path },
            _ => unreachable!("unsupported user input variant"),
        }
    }
}

impl UserInput {
    pub fn text_char_count(&self) -> usize {
        match self {
            UserInput::Text { text, .. } => text.chars().count(),
            UserInput::LocalPath { content, .. } => content.chars().count(),
            UserInput::Image { .. }
            | UserInput::LocalImage { .. }
            | UserInput::Mention { .. } => 0,
        }
    }
}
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
    pub timing: Option<TurnTiming>,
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

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnPlanUpdatedNotification {
    pub thread_id: String,
    pub turn_id: String,
    pub explanation: Option<String>,
    pub plan: Vec<TurnPlanStep>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Default, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct TurnPlanStep {
    pub step: String,
    pub status: TurnPlanStepStatus,
}

v2_enum_from_core! {
    project;
    #[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq, JsonSchema, TS)]
    #[serde(rename_all = "camelCase")]
    #[ts(export_to = "v2/")]
    pub enum TurnPlanStepStatus from CorePlanStepStatus {
        #[default]
        Pending,
        InProgress,
        Completed,
    }
}

impl From<CorePlanItemArg> for TurnPlanStep {
    fn from(value: CorePlanItemArg) -> Self {
        Self {
            step: value.step,
            status: value.status.into(),
        }
    }
}
