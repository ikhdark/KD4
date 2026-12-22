//! Persisted rollout records, provenance and wire compatibility.

use std::collections::BTreeMap;
use std::ops::Mul;
use std::sync::Arc;

use codex_utils_absolute_path::AbsolutePathBuf;
use schemars::JsonSchema;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use serde_json::Value;
use ts_rs::TS;

use crate::AgentPath;
use crate::ThreadId;
use crate::config_types::Personality;
use crate::models::PermissionProfile;
use crate::models::ResponseItem;
use crate::openai_models::ReasoningEffort as ReasoningEffortConfig;
use crate::timing::profile::TurnTiming;

use super::AgentProgressSnapshot;
use super::AskForApproval;
use super::DiagnosticOrigin;
use super::EventMsg;
use super::SessionBuildInfo;
use super::SessionMetaLine;
use super::deserialize_native_cwd;
use super::deserialize_present_option;

#[derive(Serialize, Deserialize, Debug, Clone, JsonSchema, TS)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
// This persisted public enum has hundreds of construction and match sites.
// Boxing EventMsg would be an API-wide migration for a layout-only optimization.
#[allow(clippy::large_enum_variant)]
pub enum RolloutItem {
    SessionMeta(SessionMetaLine),
    ToolManifest(ToolManifestItem),
    /// Model-invisible marker for the exact committed history prefix prepared
    /// for one physical provider attempt.
    SamplingBoundary(SamplingBoundaryItem),
    /// Model-invisible proof of a committed conversational generation.
    ReasoningGeneration(ReasoningGenerationItem),
    /// Process startup observations; never enters model or UI history.
    SessionDiagnostics(SessionDiagnosticsItem),
    /// Always-on local replay evidence. Never conversation input or acceptance proof.
    ContextReplay {
        version: u8,
        turn_id: Option<String>,
        sampling_request_id: String,
        physical_attempt_id: String,
        // Immutable evidence is shared across persistence/projection owners;
        // cloning a rollout item must not copy the entire request snapshot.
        capture: Arc<serde_json::Value>,
    },
    ResponseItem(ResponseItem),
    /// Local delivery metadata that is not part of the Responses API item.
    InterAgentCommunicationMetadata {
        trigger_turn: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        progress: Option<(AgentPath, AgentPath, AgentProgressSnapshot)>,
    },
    Compacted(CompactedItem),
    TurnContext(TurnContextItem),
    WorldState(WorldStateItem),
    /// Versioned, model-invisible source ownership co-recorded with its input.
    AdditionalContextState {
        version: u8,
        turn_id: String,
        state: serde_json::Value,
        /// Checkpoint-only companion owned by the AGENTS source manager, not
        /// evidence that the provider accepted a world-state baseline.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repository_sources: Option<serde_json::Value>,
    },
    EventMsg(EventMsg),
}

#[derive(Serialize, Deserialize, Clone, Debug, JsonSchema, TS)]
pub struct SessionDiagnosticsItem {
    pub schema_version: u8,
    pub thread_id: ThreadId,
    #[schemars(with = "String")]
    #[ts(type = "string")]
    pub startup_id: uuid::Uuid,
    pub first_observation_index: usize,
    pub observations: Vec<serde_json::Value>,
    /// Process-global journals can be joined using this identity and thread
    /// scope. It is not an authorization to retrieve other threads' records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub runtime_journal: Option<serde_json::Value>,
}

/// Persisted before consuming a physical sampling attempt. The marker's
/// position in the rollout is the history prefix transmitted by that attempt.
/// An unresolved marker makes reconstructed context provenance conservative.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, JsonSchema, TS)]
pub struct SamplingBoundaryItem {
    pub sampling_request_id: String,
    pub physical_attempt_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(default)]
    pub unresolved_context: bool,
    /// Model-invisible observation before dispatch, never a terminal result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing_checkpoint: Option<SamplingTimingCheckpoint>,
}

/// Committed canonical positions after accepting a sampling completion.
/// The digest binds this span's reasoning, not a projected or provider input.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, JsonSchema, TS)]
pub struct ReasoningGenerationItem {
    pub turn_id: String,
    pub generation: u32,
    pub start: usize,
    pub end: usize,
    pub reasoning_sha256: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, JsonSchema, TS)]
pub struct SamplingTimingCheckpoint {
    pub observed_at_unix_ms: i64,
    /// All time and effects after this observation are unknown after process loss.
    pub tail_unknown: bool,
    pub timing: Box<TurnTiming>,
    /// Versioned SHA-256 identities of captured config layers, effective turn
    /// settings, selected model metadata, and the dispatched tool manifest.
    /// These describe runtime inputs, not the repository being edited. Missing
    /// entries are unavailable observations, never evidence of equality.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub runtime_identity: BTreeMap<String, String>,
    /// Captured from this process even when SessionMeta belongs to an older
    /// process that created the rollout before resume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_build: Option<SessionBuildInfo>,
    /// When true, `timing` keeps its cumulative scalar aggregates but carries
    /// only the model requests, tool calls, and continuation receipts that are
    /// new or changed since the previous checkpoint of the same turn. Its
    /// activity timeline keeps its scalars but carries only the intervals from
    /// the previous checkpoint's last interval on, which may have been extended.
    /// Its blocking evidence keeps cumulative drop counters but carries only
    /// new or changed blocking intervals and the dependency edges added since.
    /// Readers rebuild those arrays by merging the turn's checkpoints in order,
    /// replacing intervals that start at or after the first one carried,
    /// upserting blocking intervals by ID and appending edges. Older rollouts
    /// hold full snapshots and omit this field.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub incremental: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, JsonSchema, TS)]
pub struct ContextFragmentDigest {
    pub key: String,
    pub digest: String,
}

/// Identifies the exact accepted physical request that established the
/// authoritative context baseline.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, JsonSchema, TS)]
pub struct AcceptedAttemptProvenance {
    pub sampling_request_id: String,
    pub physical_attempt_id: String,
    /// When the same prepared request was redispatched, this is the key of
    /// its pre-send boundary and retained body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub prepared_attempt_id: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, JsonSchema, TS)]
pub struct TurnContextProvenance {
    pub accepted_attempt: AcceptedAttemptProvenance,
    #[serde(default)]
    pub fragment_digests: Vec<ContextFragmentDigest>,
}

/// Canonical tool surface used for a model request.
///
/// The first occurrence of a hash carries either `manifest` or a delta from
/// `base_hash`. Later occurrences carry only `hash` and act as references.
/// Legacy records with a required `manifest` field remain valid full entries.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, JsonSchema, TS)]
pub struct ToolManifestItem {
    pub hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub added: Vec<ToolManifestDeltaEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<ToolManifestDeltaRemoval>,
}

impl ToolManifestItem {
    pub fn full(hash: String, manifest: Value) -> Self {
        Self {
            hash,
            manifest: Some(manifest),
            base_hash: None,
            added: Vec::new(),
            removed: Vec::new(),
        }
    }

    pub fn reference(hash: String) -> Self {
        Self {
            hash,
            manifest: None,
            base_hash: None,
            added: Vec::new(),
            removed: Vec::new(),
        }
    }

    pub fn delta(
        hash: String,
        base_hash: String,
        added: Vec<ToolManifestDeltaEntry>,
        removed: Vec<ToolManifestDeltaRemoval>,
    ) -> Self {
        Self {
            hash,
            manifest: None,
            base_hash: Some(base_hash),
            added,
            removed,
        }
    }

    pub fn is_reference(&self) -> bool {
        self.manifest.is_none() && self.base_hash.is_none()
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, JsonSchema, TS)]
pub struct ToolManifestDeltaEntry {
    pub collection: String,
    pub name: String,
    pub index: usize,
    pub value: Value,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, Hash, JsonSchema, TS)]
pub struct ToolManifestDeltaRemoval {
    pub collection: String,
    pub name: String,
}

/// Persisted comparison state used to resume model-visible world-state diffing.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, JsonSchema, TS)]
pub struct WorldStateItem {
    /// Full snapshots establish a new baseline; patches update the current baseline.
    pub full: bool,
    pub state: Value,
}

impl WorldStateItem {
    pub fn full(state: Value) -> Self {
        Self { full: true, state }
    }

    pub fn patch(state: Value) -> Self {
        Self { full: false, state }
    }
}

/// Half-open positions in the active source history, not the original rollout.
/// Null turn IDs explicitly preserve unknown ownership in older histories.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, JsonSchema, TS)]
pub struct CompactionTurnRange {
    pub start_index: usize,
    pub end_index_exclusive: usize,
    pub turn_id: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct CompactionOperation {
    /// The actual dispatch trigger, reason, implementation, phase and strategy.
    pub request: Value,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, JsonSchema, TS)]
pub struct CompactionSummarySource {
    pub source_index: usize,
    pub item_id: Option<String>,
    pub sha256: String,
    /// None for summaries predating provenance; never invent an ancestor.
    pub operation_id: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, JsonSchema, TS)]
pub struct CompactionProvenance {
    pub version: u8,
    pub operation_id: String,
    pub operation: CompactionOperation,
    pub thread_id: String,
    pub turn_id: String,
    pub source_window_id: Option<String>,
    /// The whole active vector was replaced, even when exact copies survive.
    pub start_index: usize,
    pub end_index_exclusive: usize,
    pub first_item_id: Option<String>,
    pub last_item_id: Option<String>,
    /// SHA-256 of serde_json's serialization of the source ResponseItem array.
    pub source_sha256: String,
    pub source_turns: Vec<CompactionTurnRange>,
    pub prior_summaries: Vec<CompactionSummarySource>,
    pub lineage_complete: bool,
    /// Observed source gaps; false is not certification of a complete rollout.
    pub incomplete_history: bool,
    pub summary_item_ids: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct CompactedItem {
    /// Replacement history carrying exactly one provider-native checkpoint.
    #[serde(deserialize_with = "deserialize_compaction_replacement")]
    pub replacement_history: Vec<ResponseItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<CompactionProvenance>,
    /// Monotonic position of this context window within the thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_number: Option<u64>,
    /// UUIDv7 identity of the first context window in this thread's window chain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_window_id: Option<String>,
    /// UUIDv7 identity of the context window immediately before this one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_window_id: Option<String>,
    /// UUIDv7 identity of this context window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_id: Option<String>,
}

fn deserialize_compaction_replacement<'de, D>(
    deserializer: D,
) -> Result<Vec<ResponseItem>, D::Error>
where
    D: Deserializer<'de>,
{
    let history = Vec::<ResponseItem>::deserialize(deserializer)?;
    if history.iter().any(|item| matches!(item, ResponseItem::Other)) {
        return Err(serde::de::Error::custom(
            "replacement history contains an unknown response item type",
        ));
    }
    let mut checkpoints = history.iter().filter_map(|item| match item {
        ResponseItem::Compaction { encrypted_content, .. } => Some(encrypted_content),
        _ => None,
    });
    match (checkpoints.next(), checkpoints.next()) {
        (Some(content), None) if !content.trim().is_empty() => Ok(history),
        _ => Err(serde::de::Error::custom(
            "replacement history must contain exactly one nonblank native compaction checkpoint",
        )),
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, JsonSchema, TS)]
pub struct TurnContextNetworkItem {
    pub allowed_domains: Vec<String>,
    pub denied_domains: Vec<String>,
}

/// An admission selection and its opaque source checkpoint. The revision may
/// contain a large fingerprint map, so overlapping context snapshots share its
/// immutable bytes. The persisted tuple still contains two JSON strings.
pub type ValidationAttempt = (String, Arc<String>);

/// Persist once per real user turn after computing that turn's model-visible
/// context updates, and again after mid-turn compaction when replacement
/// history re-establishes full context, so resume/fork replay can recover the
/// latest durable baseline.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, JsonSchema, TS)]
#[serde(deny_unknown_fields)]
pub struct TurnContextItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(deserialize_with = "deserialize_native_cwd")]
    pub cwd: AbsolutePathBuf,
    /// Effective workspace roots used to materialize symbolic
    /// `:workspace_roots` filesystem permissions in `permission_profile`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_roots: Option<Vec<AbsolutePathBuf>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_date: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    pub approval_policy: AskForApproval,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_profile: Option<PermissionProfile>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network: Option<TurnContextNetworkItem>,
    pub model: String,
    /// Resolved turn setting, not evidence of the tier sent or billed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub service_tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comp_hash: Option<String>,
    /// A missing legacy field supplies no evidence; `null` clears the setting.
    #[serde(
        default,
        deserialize_with = "deserialize_present_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[ts(optional)]
    pub personality: Option<Option<Personality>>,
    /// Authoritative validation policy. Legacy contexts inherit configured defaults.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation_mode: Option<crate::validation::ValidationMode>,
    /// Root thread and turn whose validation attempts this context shares.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation_root_turn: Option<(String, String)>,
    /// Settled admission identities, retained across compaction and recovery.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub validation_attempts: Vec<ValidationAttempt>,
    /// A missing legacy field supplies no evidence; `null` clears the setting.
    #[serde(
        default,
        deserialize_with = "deserialize_present_option",
        skip_serializing_if = "Option::is_none"
    )]
    #[ts(optional)]
    pub effort: Option<Option<ReasoningEffortConfig>>,
    /// Durable proof that this baseline was transmitted and accepted by the
    /// exact physical request named here. Legacy items omit this field and are
    /// reconstructed as an unknown baseline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_provenance: Option<TurnContextProvenance>,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(tag = "mode", content = "limit", rename_all = "snake_case")]
pub enum TruncationPolicy {
    Bytes(usize),
    Tokens(usize),
}

impl From<crate::openai_models::TruncationPolicyConfig> for TruncationPolicy {
    fn from(config: crate::openai_models::TruncationPolicyConfig) -> Self {
        let limit = usize::try_from(config.limit.max(0)).unwrap_or(usize::MAX);
        match config.mode {
            crate::openai_models::TruncationMode::Bytes => Self::Bytes(limit),
            crate::openai_models::TruncationMode::Tokens => Self::Tokens(limit),
        }
    }
}

impl TruncationPolicy {
    pub fn truncate_text(&self, content: &str) -> String {
        match self {
            TruncationPolicy::Bytes(bytes) => {
                codex_utils_string::truncate_middle_chars(content, *bytes)
            }
            TruncationPolicy::Tokens(tokens) => {
                codex_utils_string::truncate_middle_with_token_budget(content, *tokens).0
            }
        }
    }

    pub fn token_budget(&self) -> usize {
        match self {
            TruncationPolicy::Bytes(bytes) => {
                usize::try_from(codex_utils_string::approx_tokens_from_byte_count(*bytes))
                    .unwrap_or(usize::MAX)
            }
            TruncationPolicy::Tokens(tokens) => *tokens,
        }
    }

    pub fn byte_budget(&self) -> usize {
        match self {
            TruncationPolicy::Bytes(bytes) => *bytes,
            TruncationPolicy::Tokens(tokens) => {
                codex_utils_string::approx_bytes_for_tokens(*tokens)
            }
        }
    }
}

impl Mul<f64> for TruncationPolicy {
    type Output = Self;

    fn mul(self, multiplier: f64) -> Self::Output {
        match self {
            TruncationPolicy::Bytes(bytes) => {
                TruncationPolicy::Bytes((bytes as f64 * multiplier).ceil() as usize)
            }
            TruncationPolicy::Tokens(tokens) => {
                TruncationPolicy::Tokens((tokens as f64 * multiplier).ceil() as usize)
            }
        }
    }
}

impl EventMsg {
    /// Diagnostic observations with no canonical replacement. Live-view deltas
    /// that mirror already recorded text or output do not belong here.
    pub fn is_rollout_diagnostic(&self) -> bool {
        matches!(
            self,
            Self::Warning(_)
                | Self::Error(_)
                | Self::StreamError(_)
                | Self::ModelReroute(_)
                | Self::ModelVerification(_)
                | Self::TurnPhaseChanged(_)
                | Self::SafetyBuffering(_)
                | Self::AgentReasoningSectionBreak(_)
                | Self::McpToolCallProgress(_)
                | Self::McpStartupUpdate(_)
                | Self::McpStartupComplete(_)
                | Self::DeprecationNotice(_)
        )
    }
}

impl RolloutItem {
    pub fn is_origin_diagnostic(&self) -> bool {
        matches!(self, Self::EventMsg(event) if event.is_rollout_diagnostic())
            || matches!(self, Self::ResponseItem(
                ResponseItem::FunctionCall { .. }
                | ResponseItem::CustomToolCall { .. }
                | ResponseItem::ToolSearchCall { .. }
            ))
    }
}

pub const CURRENT_ROLLOUT_FORMAT_VERSION: u32 = 1;

#[derive(Clone)]
pub struct RolloutLine {
    pub timestamp: String,
    pub item: RolloutItem,
}

#[derive(Serialize, JsonSchema)]
struct RolloutLineSchema<'a> {
    pub timestamp: &'a str,
    #[schemars(range(min = "CURRENT_ROLLOUT_FORMAT_VERSION", max = "CURRENT_ROLLOUT_FORMAT_VERSION"))]
    pub format_version: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diagnostic_origin: Option<&'a DiagnosticOrigin>,
    #[serde(flatten)]
    pub item: &'a RolloutItem,
}

impl JsonSchema for RolloutLine {
    fn schema_name() -> String {
        "RolloutLine".to_string()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::schema::Schema {
        let mut schema = RolloutLineSchema::json_schema(generator);
        // Only the recorder's completed-command encoding supports this
        // alias. Keep it out of TurnItem's general-purpose representation.
        let alias: schemars::schema::Schema = serde_json::from_value(serde_json::json!({
            "if": {"properties": {"payload": {
                "type": "object",
                "required": ["type", "item"],
                "properties": {
                    "type": {"const": "item_completed"},
                    "item": {"type": "object", "required": ["stdout_from_aggregated_output"]}
                }
            }}},
            "then": {"properties": {"payload": {"properties": {"item": {
                "required": ["type", "aggregated_output"],
                "properties": {
                    "type": {"const": "CommandExecution"},
                    "stdout_from_aggregated_output": {"const": true},
                    "aggregated_output": {"type": "string"}
                },
                "not": {"required": ["stdout"]}
            }}}}}
        })).expect("valid command stdout alias schema");
        if let schemars::schema::Schema::Object(object) = &mut schema {
            object.subschemas().all_of.get_or_insert_default().push(alias);
        }
        schema
    }
}

impl Serialize for RolloutLine {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        RolloutLineSchema {
            timestamp: &self.timestamp,
            format_version: CURRENT_ROLLOUT_FORMAT_VERSION,
            diagnostic_origin: None,
            item: &self.item,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for RolloutLine {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Self::decode_json_value(Value::deserialize(deserializer)?)
    }
}

impl RolloutLine {
    /// Decode a JSON value that the caller already owns, without rebuilding
    /// the JSON tree through another serde deserialization.
    pub fn from_json_value(value: Value) -> Result<Self, serde_json::Error> {
        Self::decode_json_value(value)
    }

    fn decode_json_value<E: serde::de::Error>(mut value: Value) -> Result<Self, E> {
        let fields = value
            .as_object_mut()
            .ok_or_else(|| E::custom("rollout line must be an object"))?;
        let timestamp = fields
            .remove("timestamp")
            .ok_or_else(|| E::missing_field("timestamp"))?;
        let timestamp = serde_json::from_value(timestamp).map_err(E::custom)?;
        let version = fields
            .remove("format_version")
            .ok_or_else(|| E::missing_field("format_version"))?;
        let version = serde_json::from_value::<u32>(version).map_err(E::custom)?;
        if version != CURRENT_ROLLOUT_FORMAT_VERSION {
            return Err(E::custom(format!(
                "unsupported rollout format version {version}; this build supports version {CURRENT_ROLLOUT_FORMAT_VERSION}"
            )));
        }
        // Older request totals include a separate skills bucket. Preserve
        // its contribution without changing totals or emitting the retired key.
        if fields.get("type").and_then(Value::as_str) == Some("event_msg")
            && let Some(requests) = fields.get_mut("payload")
                .filter(|event| matches!(event.get("type").and_then(Value::as_str), Some("task_complete" | "turn_aborted")))
                .and_then(|event| event.pointer_mut("/timing/modelRequests"))
                .and_then(Value::as_array_mut)
        {
            for request in requests {
                if let Some(categories) = request.get_mut("requestTokenCategories").and_then(Value::as_object_mut)
                    && let Some(skills) = categories.remove("skills").and_then(|value| value.as_u64())
                    && skills != 0
                {
                    let other = categories.entry("otherInjectedContext").or_insert(Value::from(0));
                    *other = other.as_u64().and_then(|count| count.checked_add(skills))
                        .ok_or_else(|| E::custom("invalid legacy injected context token count"))?.into();
                }
            }
        }
        if let Some(item) = fields
            .get_mut("payload")
            .filter(|event| matches!(event.get("type").and_then(Value::as_str), Some("item_started" | "item_completed")))
            .and_then(|event| event.get_mut("item"))
            .filter(|item| item.get("type").and_then(Value::as_str) == Some("UserMessage"))
        {
            crate::user_input::discard_retired_selections(item.get_mut("content"));
        }

        if let Some(item) = fields
            .get_mut("payload")
            .and_then(Value::as_object_mut)
            .filter(|payload| payload.get("type").and_then(Value::as_str) == Some("item_completed"))
            .and_then(|payload| payload.get_mut("item"))
            .and_then(Value::as_object_mut)
            && let Some(alias) = item.remove("stdout_from_aggregated_output")
        {
            if alias != Value::Bool(true)
                || item.get("type").and_then(Value::as_str) != Some("CommandExecution")
                || item.contains_key("stdout")
            {
                return Err(E::custom("invalid command stdout alias"));
            }
            let output = item
                .get("aggregated_output")
                .and_then(Value::as_str)
                .ok_or_else(|| E::custom("missing command stdout alias target"))?;
            item.insert("stdout".into(), Value::String(output.to_owned()));
        }

        let item = serde_json::from_value(Value::Object(std::mem::take(fields)))
            .map_err(E::custom)?;
        Ok(Self { timestamp, item })
    }
}
