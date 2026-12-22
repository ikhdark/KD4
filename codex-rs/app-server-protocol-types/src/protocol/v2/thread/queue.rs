use super::Turn;
use crate::protocol::v2::AdditionalContextEntry;
use crate::protocol::v2::UserInput;
use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

/// A durable follow-up, in queue order. Starting it uses the current thread settings.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct QueuedSubmission {
    pub id: String,
    pub client_user_message_id: Option<String>,
    pub input: Vec<UserInput>,
    /// Stored with the input; input-only edits preserve these fragments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub additional_context: Option<IndexMap<String, AdditionalContextEntry>>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadQueueListParams {
    #[schemars(length(min = 1))]
    pub thread_id: String,
    #[ts(optional = nullable)]
    pub cursor: Option<String>,
    /// Defaults to 100. The server clamps supplied values to 1–100, including zero to one.
    #[ts(optional = nullable)]
    pub limit: Option<u32>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadQueueListResponse {
    pub data: Vec<QueuedSubmission>,
    pub next_cursor: Option<String>,
    /// Absent on older peers, not proof that no submission was accepted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub snapshot: Option<ThreadQueueSnapshot>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadQueueSnapshot {
    #[ts(type = "number")]
    pub revision: u64,
    /// True when update, delete, reorder, and start enforce `expectedRevision`.
    /// Do not send guarded operations to a peer that did not advertise support.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub supports_expected_revision: Option<bool>,
    /// Only send turn/steer with queuedSubmissionId and expectedRevision to supporting peers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub supports_queued_steer: Option<bool>,
    /// True when add stores additionalContext for both start and guarded steer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub supports_additional_context: Option<bool>,
    /// Entries without a subscribed automatic starter on this server. This
    /// can change without a revision change; it does not grant start authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub manual_only_submission_ids: Option<Vec<String>>,
    pub paused: bool,
    pub pending_start: Option<ThreadQueuePendingStart>,
    /// Bounded recent receipts. An absent ID is unknown/expired, never proof of
    /// rejection or permission to resubmit potentially accepted input.
    pub accepted_submissions: Vec<ThreadQueueAcceptedSubmission>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadQueuePendingStart {
    pub queued_submission_id: String,
    pub turn_id: String,
    /// Correlates a keyed add even when its acknowledgement was lost.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub client_user_message_id: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadQueueAcceptedSubmission {
    pub queued_submission_id: String,
    pub turn_id: String,
    /// Correlates a keyed add even when its acknowledgement was lost.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub client_user_message_id: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadQueueAddParams {
    #[schemars(length(min = 1))]
    pub thread_id: String,
    /// Must contain usable input. Instructions are limited to 1,048,576 characters.
    /// Local-path attachments allow up to 32 MiB total, subject to locator and transport limits.
    /// The durable queue holds at most 100 entries and 16 MiB of serialized state, including sealed local images.
    #[schemars(length(min = 1))]
    #[ts(as = "Vec<crate::protocol::v2::turn::SubmittedUserInput>")]
    pub input: Vec<UserInput>,
    /// Same context limits as turn/start. Part of keyed retry identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub additional_context: Option<IndexMap<String, AdditionalContextEntry>>,
    /// Stable identity within this thread. Retrying the same input returns the existing
    /// submission while its entry or bounded receipt is retained; different input conflicts.
    /// Supply an ID for retry recovery. Omission requests an unkeyed add, not a safe retry.
    #[ts(optional = nullable)]
    pub client_user_message_id: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadQueueAddResponse {
    pub queued_submission: QueuedSubmission,
    /// Revision committed by this call. Absent on older peers, no-ops, and replays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub revision: Option<u64>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadQueueUpdateParams {
    #[schemars(length(min = 1))]
    pub thread_id: String,
    #[schemars(length(min = 1))]
    pub queued_submission_id: String,
    /// Replacement input must contain usable content.
    #[schemars(length(min = 1))]
    #[ts(as = "Vec<crate::protocol::v2::turn::SubmittedUserInput>")]
    pub input: Vec<UserInput>,
    /// When present, require this snapshot revision before making a new change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable, type = "number | null")]
    pub expected_revision: Option<u64>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadQueueUpdateResponse {
    pub queued_submission: QueuedSubmission,
    /// Revision committed by this call. Absent on older peers, no-ops, and replays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub revision: Option<u64>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadQueueReplaceParams {
    #[schemars(length(min = 1))]
    pub thread_id: String,
    #[schemars(length(min = 1))]
    pub queued_submission_id: String,
    /// Revision from the same queue snapshot as the selected submission.
    #[ts(type = "number")]
    pub expected_revision: u64,
    /// Replacement input must contain usable content.
    #[schemars(length(min = 1))]
    #[ts(as = "Vec<crate::protocol::v2::turn::SubmittedUserInput>")]
    pub input: Vec<UserInput>,
    /// When true, omit input from the acknowledgement without changing the
    /// stored submission, revision, or retry identity. Older servers may
    /// still echo the full input. Omitted, null or false keeps the legacy response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub omit_echoed_input: Option<bool>,
    /// Supply and retain this ID before sending if the outcome must be recoverable.
    /// Format: `<expectedRevision>:<canonical lowercase UUID>`. The decimal prefix
    /// must match `expectedRevision`; omission is supported but cannot be looked up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "nullable_replacement_operation_id_schema")]
    #[ts(optional = nullable)]
    pub operation_id: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadQueueReplaceResponse {
    /// Acknowledges the replacement. With `operationId`, both the initial reply
    /// and retries omit inherited `additionalContext`. With `omitEchoedInput`
    /// supported and requested, `input` is empty in the reply only. Use the
    /// queue list for the authoritative pending submission.
    pub queued_submission: QueuedSubmission,
    /// One pending submission superseded if its effective input changed, otherwise zero.
    /// Absent only when reading a response from a legacy server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "nullable_zero_or_one_schema")]
    #[ts(optional)]
    pub pending_submissions_superseded: Option<u8>,
    /// Deprecated compatibility field; current servers always return zero.
    /// Legacy servers could return one; neither value proves a provider request was prevented.
    #[schemars(schema_with = "zero_or_one_schema")]
    pub obsolete_model_requests_prevented: u8,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadQueueReplaceStatusParams {
    #[schemars(length(min = 1))]
    pub thread_id: String,
    /// Exact operation identity supplied to `thread/queue/replace`.
    #[schemars(schema_with = "replacement_operation_id_schema")]
    pub operation_id: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadQueueReplaceReceipt {
    pub queued_submission_id: String,
    /// Original pending-submission supersession count; absent on legacy servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "nullable_zero_or_one_schema")]
    #[ts(optional)]
    pub pending_submissions_superseded: Option<u8>,
    /// Deprecated compatibility field; current servers always return zero.
    /// Legacy servers could return one.
    #[schemars(schema_with = "zero_or_one_schema")]
    pub obsolete_model_requests_prevented: u8,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadQueueReplaceStatusResponse {
    /// A committed operation's disposition, or null if no receipt is retained.
    /// At most 100 receipts per thread are kept, further bounded by the queue's
    /// storage budget. A null receipt is not proof of rejection: refresh
    /// `thread/queue/list` to reconcile current state; do not blindly resubmit.
    #[schemars(required, schema_with = "nullable_replacement_receipt_schema")]
    pub receipt: Option<ThreadQueueReplaceReceipt>,
}

// Bound 20-digit revisions by u64::MAX: the first differing digit must be lower.
const REPLACEMENT_OPERATION_ID_PATTERN: &str = "^(0|[1-9][0-9]{0,18}|1[0-7][0-9]{18}|18[0-3][0-9]{17}|184[0-3][0-9]{16}|1844[0-5][0-9]{15}|18446[0-6][0-9]{14}|184467[0-3][0-9]{13}|1844674[0-3][0-9]{12}|184467440[0-6][0-9]{10}|1844674407[0-2][0-9]{9}|18446744073[0-6][0-9]{8}|1844674407370[0-8][0-9]{6}|18446744073709[0-4][0-9]{5}|184467440737095[0-4][0-9]{4}|18446744073709550[0-9]{3}|18446744073709551[0-5][0-9]{2}|1844674407370955160[0-9]{1}|1844674407370955161[0-4]|18446744073709551615):[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$";

fn replacement_operation_id_schema(
    generator: &mut schemars::r#gen::SchemaGenerator,
) -> schemars::schema::Schema {
    operation_id_pattern(String::json_schema(generator), generator)
}

fn nullable_replacement_operation_id_schema(
    generator: &mut schemars::r#gen::SchemaGenerator,
) -> schemars::schema::Schema {
    operation_id_pattern(Option::<String>::json_schema(generator), generator)
}

fn operation_id_pattern(
    schema: schemars::schema::Schema,
    generator: &mut schemars::r#gen::SchemaGenerator,
) -> schemars::schema::Schema {
    let mut schema = schema.into_object();
    schema.string().pattern = Some(REPLACEMENT_OPERATION_ID_PATTERN.to_owned());
    // Some regex validators let $ match before the final newline. The string
    // type on this negated clause keeps an optional operation ID nullable.
    let mut invalid_characters = String::json_schema(generator).into_object();
    invalid_characters.string().pattern = Some("[^0-9a-f:-]".to_owned());
    schema.subschemas().not = Some(Box::new(invalid_characters.into()));
    schema.into()
}

fn zero_or_one_schema(generator: &mut schemars::r#gen::SchemaGenerator) -> schemars::schema::Schema {
    let mut schema = u8::json_schema(generator).into_object();
    schema.enum_values = Some(vec![0.into(), 1.into()]);
    schema.into()
}

fn nullable_zero_or_one_schema(
    generator: &mut schemars::r#gen::SchemaGenerator,
) -> schemars::schema::Schema {
    let mut schema = Option::<u8>::json_schema(generator).into_object();
    schema.enum_values = Some(vec![0.into(), 1.into(), serde_json::Value::Null]);
    schema.into()
}

fn nullable_replacement_receipt_schema(
    generator: &mut schemars::r#gen::SchemaGenerator,
) -> schemars::schema::Schema {
    generator.subschema_for::<Option<ThreadQueueReplaceReceipt>>()
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadQueueDeleteParams {
    #[schemars(length(min = 1))]
    pub thread_id: String,
    #[schemars(length(min = 1))]
    pub queued_submission_id: String,
    /// When present, require this snapshot revision before making a new change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable, type = "number | null")]
    pub expected_revision: Option<u64>,
    /// For a standalone delete with expectedRevision, recheck automatic start
    /// of the newly exposed head. Omit for clear, edit, and transfer operations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable)]
    pub wake_next: Option<bool>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadQueueDeleteResponse {
    pub deleted: bool,
    /// Revision committed by this call. Absent on older peers, no-ops, and replays.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub revision: Option<u64>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadQueueReorderParams {
    #[schemars(length(min = 1))]
    pub thread_id: String,
    /// Listed entries move to the front; omitted entries retain their relative order.
    /// Listed IDs must be nonempty and unique.
    #[schemars(schema_with = "unique_queued_submission_ids_schema")]
    pub queued_submission_ids: Vec<String>,
    /// When present, require this snapshot revision before making a new change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable, type = "number | null")]
    pub expected_revision: Option<u64>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadQueueReorderResponse {
    /// Revision committed by this call. Absent on older peers and no-ops.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub revision: Option<u64>,
}

fn unique_queued_submission_ids_schema(
    generator: &mut schemars::r#gen::SchemaGenerator,
) -> schemars::schema::Schema {
    let mut schema = Vec::<String>::json_schema(generator).into_object();
    let mut id = String::json_schema(generator).into_object();
    id.string.get_or_insert_with(Default::default).min_length = Some(1);
    let array = schema.array.get_or_insert_with(Default::default);
    array.unique_items = Some(true);
    array.items = Some(schemars::schema::SingleOrVec::Single(Box::new(id.into())));
    schema.into()
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadQueueStartParams {
    #[schemars(length(min = 1))]
    pub thread_id: String,
    #[schemars(length(min = 1))]
    pub queued_submission_id: String,
    /// When present, require this snapshot revision before making a new change.
    /// Already accepted starts can still be replayed; no new turn is dispatched on a mismatch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional = nullable, type = "number | null")]
    pub expected_revision: Option<u64>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadQueueStartResponse {
    pub turn: Turn,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ThreadQueueChangedNotification {
    pub thread_id: String,
    /// Committed revision at publication; this is an invalidation, not a queue
    /// snapshot. Notifications may coalesce; refresh after reconnect or a lost
    /// acknowledgement. A replacement no-op does not advance the revision.
    /// An invalidation without a revision may signal changed automatic-start capabilities.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    #[ts(type = "number")]
    pub revision: Option<u64>,
}

