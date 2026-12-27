//! Persisted rollout records, provenance and wire compatibility.

mod compaction;
mod line_codec;
mod tool_manifest;
mod truncation_policy;

use std::collections::BTreeMap;
use std::sync::Arc;

use codex_utils_absolute_path::AbsolutePathBuf;
use schemars::JsonSchema;
use serde::Deserialize;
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
use super::EventMsg;
use super::SessionBuildInfo;
use super::SessionMetaLine;
use super::deserialize_native_cwd;
use super::deserialize_present_option;
pub use compaction::CompactedItem;
pub use compaction::CompactionOperation;
pub use compaction::CompactionProvenance;
pub use compaction::CompactionSummarySource;
pub use compaction::CompactionTurnRange;
pub use line_codec::CURRENT_ROLLOUT_FORMAT_VERSION;
pub use line_codec::RolloutLine;
pub use tool_manifest::ToolManifestDeltaEntry;
pub use tool_manifest::ToolManifestDeltaRemoval;
pub use tool_manifest::ToolManifestItem;
pub use truncation_policy::TruncationPolicy;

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
    /// Resolved turn setting, not evidence of the tier sent or billed. A worker
    /// has none of its own, so it records what its root had.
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
