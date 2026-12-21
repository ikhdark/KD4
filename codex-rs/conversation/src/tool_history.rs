mod artifact_pins;
mod checkpoint_pins;
mod mutations;
mod operation_archive;
mod persistence;
mod phase_checkpoint;
mod read_evidence;
mod receipts;
mod recovery;
mod retention;
mod sources;
mod workspace_calls;

pub use artifact_pins::COMPACTION_ARTIFACT_PIN_TOKEN_BUDGET;
pub use artifact_pins::PreparedArtifactPins;
pub use checkpoint_pins::projection::SamplingProjectionAnchor;
pub use checkpoint_pins::projection::ToolHistoryProjection;
pub use checkpoint_pins::projection::ToolHistorySubstitution;
pub use checkpoint_pins::projection::substitutions_match_items;
pub use checkpoint_pins::projection::substitutions_overlap_items;
pub use mutations::ToolHistoryMutation;
pub use operation_archive::archive_operation_attempt;

pub use persistence::ToolHistoryJournalWriter;
pub use persistence::ToolHistoryLoadOutcome;
pub use persistence::load_tool_history_state_for_fork;
pub use persistence::load_tool_history_state_for_initialization;
pub use persistence::persist_tool_history_mutations_with_writer;
pub use persistence::persist_tool_history_state;
pub use persistence::persist_tool_history_state_with_writer;
pub use phase_checkpoint::PressureRetirementTrigger;
pub use phase_checkpoint::is_pressure_retirement_checkpoint_text;
pub use phase_checkpoint::phase_checkpoint_ids;
pub(crate) use phase_checkpoint::pressure_reasoning_receipts;
pub use phase_checkpoint::pressure_retirement_checkpoint;
pub use read_evidence::ReadStatusQuery;
pub use read_evidence::compact_read_evidence;
pub use receipts::*;
pub use retention::prepare_tool_history_state;
pub use retention::remint_tool_history_state_for_fork;
pub use sources::SourceDependencyV1;
pub(crate) use sources::source_dependency_overlaps;
pub(crate) use sources::source_locator_key;
pub use workspace_calls::WorkspaceCallClassification;
pub use workspace_calls::classify_workspace_tool_call;
pub use workspace_calls::classify_workspace_tool_call_at_admission;
pub use workspace_calls::source_dependencies_for_tool_call_with_parsed_arguments;
pub use workspace_calls::tool_observes_workspace;

use checkpoint_pins::CheckpointPins;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseItem;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;

use crate::workspace::WorkspaceEvidenceIdentity;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ModelGenerationId {
    pub turn_id: String,
    pub ordinal: u32,
}

/// Model-visible form in which a tool result last reached the provider.
///
/// Recorded from the request input that was actually sent, never from a
/// projection that was only prepared. Later requests keep or lower the form
/// but never raise it: a result the provider already saw compacted or omitted
/// is not re-expanded when pressure eases, so the cached prefix survives.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExposedRepresentation {
    Raw,
    Compact { sha256: String },
    Omitted,
}

impl ExposedRepresentation {
    fn rank(&self) -> u8 {
        match self {
            Self::Raw => 0,
            Self::Compact { .. } => 1,
            Self::Omitted => 2,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ToolHistoryCandidate {
    pub call_id: String,
    pub tool_identity: String,
    pub semantic_class: String,
    #[serde(default = "default_true")]
    pub successful: bool,
    #[serde(default)]
    pub source_dependencies: BTreeSet<SourceDependencyV1>,
    #[serde(default = "default_true")]
    pub source_dependencies_current: bool,
    pub artifact_id: String,
    pub artifact_bytes: u64,
    pub artifact_sha256: String,
    pub original_output_sha256: String,
    pub original_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preserved_non_text_tokens: Option<u64>,
    // Snapshots share the output bytes; a new representation replaces the
    // pointer without changing snapshots already in preparation.
    #[serde(rename = "bounded_digest")]
    pub bounded_model_output: Arc<String>,
    pub complete: bool,
    pub projection_eligible: bool,
    pub proof_identity: Option<String>,
    pub supersession_identity: Option<String>,
    pub consumed_by_generation: Option<ModelGenerationId>,
    #[serde(skip)]
    pub derived: ToolHistoryCandidateDerived,
}

#[derive(Clone, Debug, Default)]
pub struct ToolHistoryCandidateDerived {
    receipt_id: String,
    bounded_model_output_sha256: String,
    bounded_model_output_tokens: u64,
    receipt: Option<Arc<str>>,
    receipt_tokens: u64,
    checkpoint_pin: std::sync::OnceLock<Option<Arc<CheckpointPins>>>,
}

impl PartialEq for ToolHistoryCandidateDerived {
    fn eq(&self, other: &Self) -> bool {
        // Lazy acquisition state is not part of evidence or candidate identity.
        self.receipt_id == other.receipt_id
            && self.bounded_model_output_sha256 == other.bounded_model_output_sha256
            && self.bounded_model_output_tokens == other.bounded_model_output_tokens
            && self.receipt == other.receipt
            && self.receipt_tokens == other.receipt_tokens
    }
}

impl Eq for ToolHistoryCandidateDerived {}

impl ToolHistoryCandidate {
    pub(crate) fn artifact_reference(&self) -> (u64, String) {
        (self.artifact_bytes, self.artifact_sha256.clone())
    }
}

/// Optional typed acquisition provenance extends the existing immutable origin;
/// legacy three-element origins remain readable and never acquire typed proof.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct ArtifactOrigin(
    String,
    u64,
    String,
    #[serde(default, skip_serializing_if = "Option::is_none")] Option<SourceInspectionOrigin>,
);

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SourceInspectionOrigin {
    pub start: codex_agent_task_store::SourceInspectionStart,
    pub environment_id: String,
    pub canonical_uri: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct RecoveredArtifactCoverage {
    bytes: u64,
    sha256: String,
    selectors: Vec<serde_json::Value>,
    // Older ledgers may have truncated an unmarked directory at capacity.
    // An explicit false distinguishes new, exactly-full directories.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    legacy_selectors_saturated: Option<bool>,
    // Exact native acquisition only; hydrated searches and legacy coverage do
    // not become inspection proof when this history is resumed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    source_inspection_selectors: Vec<serde_json::Value>,
}

/// Exact historical projection observed on a completed sampling request.
/// This carries no assertion that the retry still resolves the failure.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RetiredFailurePin {
    raw_sha256: String,
    artifact_id: String,
    artifact_sha256: String,
    artifact_bytes: u64,
    output: String,
    argument_stub: Option<String>,
}

impl RetiredFailurePin {
    fn matches(&self, candidate: &ToolHistoryCandidate) -> bool {
        !candidate.successful
            && candidate.artifact_pin_available()
            && self.raw_sha256 == candidate.derived.bounded_model_output_sha256
            && self.artifact_id == candidate.artifact_id
            && self.artifact_sha256 == candidate.artifact_sha256
            && self.artifact_bytes == candidate.artifact_bytes
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct ToolHistoryState {
    /// Attempt references share the existing checkpoint/journal and retain
    /// their originating thread/call across compaction and fork reminting.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    operation_attempts: BTreeMap<String, crate::operation_history::OperationAttempts>,
    #[serde(default)]
    candidates: BTreeMap<String, ToolHistoryCandidate>,
    /// Observation order replayed by existing registration mutations. Opaque
    /// call IDs and content hashes are not chronology; legacy order is unknown.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    observation_order: Vec<String>,
    /// Exposure is independent of artifact retention. Otherwise old results
    /// without artifacts keep unread priority and evict newer source evidence.
    #[serde(default)]
    untracked_consumption: BTreeMap<String, ModelGenerationId>,
    /// First observed consumption order, replayed by the existing consumption
    /// journal. Turn IDs themselves are opaque and must not be sorted as time.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    consumption_turns: Vec<String>,
    /// The most complete representation of each output a sent request has
    /// exposed to the model. Entries only move toward a more complete form.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    exposed_representations: BTreeMap<String, ExposedRepresentation>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    retired_failure_pins: BTreeMap<String, RetiredFailurePin>,
    /// Successful artifact recovery proves reuse of the originating observation.
    /// Call IDs survive fork reminting; legacy ledgers start without reuse hints.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    recovered_call_ids: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    recovered_ranges: BTreeMap<String, Vec<serde_json::Value>>,
    // Legacy call-keyed ranges above have no coordinate identity and cannot
    // certify source coverage. New coverage belongs to immutable artifact bytes.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    recovered_artifacts: BTreeMap<String, RecoveredArtifactCoverage>,
    #[serde(default)]
    workspace_evidence: BTreeMap<String, WorkspaceEvidenceObservation>,
    /// Exact, bounded nested results can survive invalidation of their carrier.
    /// Legacy ledgers have no such provenance and continue to fail closed.
    #[serde(default)]
    code_mode_nested_evidence: BTreeMap<String, BTreeMap<String, NestedWorkspaceEvidence>>,
    #[serde(default)]
    internal_artifact_origins: BTreeMap<String, ArtifactOrigin>,
    /// Exact transitive ownership of compact overflow directories, in the
    /// existing history checkpoint/journal rather than a separate ledger.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    artifact_directory_members: BTreeMap<String, BTreeSet<String>>,
    #[serde(skip)]
    artifact_call_ids: BTreeMap<String, String>,

}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
struct NestedWorkspaceEvidence {
    observation: WorkspaceEvidenceObservation,
    output: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct WorkspaceEvidenceObservation {
    call_id: String,
    output_sha256: String,
    #[serde(default = "default_true")]
    successful: bool,
    #[serde(default)]
    revision: Option<WorkspaceEvidenceIdentity>,
    #[serde(default)]
    source_dependencies: BTreeSet<SourceDependencyV1>,
    // Recorded paths are attribution, not necessarily an exhaustive input set.
    #[serde(default)]
    source_scope_complete: bool,
    // Older argv parsers could omit grep inputs while claiming complete scope.
    #[serde(default)]
    source_scope_version: u8,
    #[serde(default = "default_true")]
    source_dependencies_current: bool,
}

impl ToolHistoryState {
    pub fn operation_attempt_advisory(
        &self,
        attempt: &crate::operation_history::OperationAttempt,
    ) -> crate::operation_history::OperationAttemptAdvisory {
        crate::operation_history::OperationAttempts::advisory_for(
            self.operation_attempts.get(&attempt.operation),
            attempt,
        )
    }

    /// Private owner API: restore one exact attempt, without giving the model
    /// access to persisted invocation parameters via a tool-output artifact.
    pub async fn read_operation_attempt_original(
        &self,
        codex_home: &Path,
        storage_thread_id: &str,
        origin_thread_id: &str,
        call_id: &str,
    ) -> Result<Option<crate::operation_history::OperationAttempt>, String> {
        let mut matches = self.operation_attempts.values().flat_map(crate::operation_history::OperationAttempts::iter)
            .filter(|attempt| attempt.thread_id == origin_thread_id && attempt.call_id == call_id);
        let Some(attempt) = matches.next() else { return Ok(None) };
        if matches.next().is_some() {
            return Err("ambiguous operation attempt origin".into());
        }
        operation_archive::read_operation_attempt_original(codex_home, storage_thread_id, attempt.clone())
            .await.map(Some)
    }

    fn is_persisted_empty(&self) -> bool {
        self.operation_attempts.is_empty()
            && self.candidates.is_empty()
            && self.untracked_consumption.is_empty()
            && self.internal_artifact_origins.is_empty()
            && self.workspace_evidence.is_empty()
            && self.code_mode_nested_evidence.is_empty()
            && self.exposed_representations.is_empty()
            && self.retired_failure_pins.is_empty()
            && self.recovered_call_ids.is_empty()
            && self.recovered_ranges.is_empty()
            && self.recovered_artifacts.is_empty()
    }

    pub fn register(&mut self, candidate: ToolHistoryCandidate) {
        self.register_candidate(candidate, true);
    }

    fn register_candidate(&mut self, mut candidate: ToolHistoryCandidate, derive: bool) -> bool {
        // A settled archive can replace the original candidate after a writer
        // invalidated it. Changing its representation cannot refresh its source.
        if let Some(previous) = self.candidates.get(&candidate.call_id) {
            candidate.source_dependencies_current &= previous.source_dependencies_current;
            if candidate.consumed_by_generation.is_none()
                && previous.artifact_id == candidate.artifact_id
                && previous.artifact_sha256 == candidate.artifact_sha256
                && previous.bounded_model_output == candidate.bounded_model_output
            {
                candidate.consumed_by_generation = previous.consumed_by_generation.clone();
            }
        }
        if self.workspace_evidence.get(&candidate.call_id)
            .is_some_and(|observed| !observed.source_dependencies_current)
        {
            candidate.source_dependencies_current = false;
        }
        if !self.candidates.contains_key(&candidate.call_id)
            && !self.workspace_evidence.contains_key(&candidate.call_id)
        {
            self.observation_order.push(candidate.call_id.clone());
        }
        let untracked_consumption = self.untracked_consumption.remove(&candidate.call_id);
        if candidate.consumed_by_generation.is_none() {
            candidate.consumed_by_generation.clone_from(&untracked_consumption);
        }
        if derive {
            if let Some(previous) = self.candidates.get(&candidate.call_id) {
                // Compare the reconciled persisted inputs without deriving the receipt again.
                candidate.derived = previous.derived.clone();
                if candidate == *previous {
                    return untracked_consumption.is_some();
                }
            }
            candidate.refresh_derived();
        }
        let call_id = candidate.call_id.clone();
        let artifact_id = candidate.artifact_id.clone();
        let replaced = self.candidates.insert(call_id.clone(), candidate);

        if let Some(replaced) = replaced
            && replaced.artifact_id != artifact_id
            && self.artifact_call_ids.get(&replaced.artifact_id) == Some(&call_id)
        {
            self.rebuild_artifact_mapping(&replaced.artifact_id);
        }

        // Use the same precedence as resume: explicit observation provenance
        // wins over candidates sharing the immutable byte artifact.
        if let Some(ArtifactOrigin(origin, _, _, _)) =
            self.internal_artifact_origins.get(&artifact_id)
        {
            self.artifact_call_ids.insert(artifact_id, origin.clone());
        } else {
            self.artifact_call_ids
                .entry(artifact_id)
                .and_modify(|origin| {
                    if call_id < *origin {
                        origin.clone_from(&call_id);
                    }
                })
                .or_insert(call_id);
        }
        true
    }

    pub fn reserved_call_ids(&self) -> std::collections::HashSet<String> {
        self.observation_order.iter().cloned().collect()
    }

    fn refresh_derived_and_indexes(&mut self) {
        for candidate in self.candidates.values_mut() {
            candidate.refresh_derived();
        }
        self.rebuild_artifact_index();
    }

    fn rebuild_artifact_index(&mut self) {
        self.artifact_call_ids = self
            .internal_artifact_origins
            .iter()
            .map(|(id, ArtifactOrigin(call_id, _, _, _))| (id.clone(), call_id.clone()))
            .collect();
        for (call_id, candidate) in &self.candidates {
            self.artifact_call_ids
                .entry(candidate.artifact_id.clone())
                .or_insert_with(|| call_id.clone());
        }
    }

    fn rebuild_artifact_mapping(&mut self, artifact_id: &str) {
        self.artifact_call_ids.remove(artifact_id);
        let origin = self
            .internal_artifact_origins
            .get(artifact_id)
            .map(|ArtifactOrigin(call_id, _, _, _)| call_id)
            .or_else(|| {
                self.candidates
                    .iter()
                    .find(|(_, candidate)| candidate.artifact_id == artifact_id)
                    .map(|(call_id, _)| call_id)
            });
        if let Some(call_id) = origin {
            self.artifact_call_ids
                .insert(artifact_id.to_string(), call_id.clone());
        }
    }

    fn artifact_identity(&self, id: &str) -> Option<(u64, &str)> {
        if let Some(ArtifactOrigin(_, bytes, sha, _)) = self.internal_artifact_origins.get(id) {
            return Some((*bytes, sha));
        }
        let call = self.artifact_call_ids.get(id)?;
        let candidate = self.candidates.get(call)?;
        (candidate.artifact_id == id)
            .then_some((candidate.artifact_bytes, candidate.artifact_sha256.as_str()))
    }

    fn artifact_pin_source_invalidated(&self, candidate: &ToolHistoryCandidate) -> bool {
        // A code-mode carrier records no dependencies of its own; its
        // workspace observation owns freshness.
        !candidate.source_dependencies_current
            || self.workspace_evidence.get(&candidate.call_id)
                .is_some_and(|observation| !observation.source_dependencies_current)
    }
}

fn default_true() -> bool {
    true
}

pub fn canonical_textual_output_identity(
    item: &ResponseItem,
) -> Option<(&str, Cow<'_, str>)> {
    let (call_id, body) = textual_output_body(item)?;
    canonical_model_visible_output_text(body).map(|text| (call_id, text))
}

fn textual_output_body(item: &ResponseItem) -> Option<(&str, &FunctionCallOutputBody)> {
    match item {
        ResponseItem::FunctionCallOutput {
            call_id, output, ..
        }
        | ResponseItem::CustomToolCallOutput {
            call_id, output, ..
        } => Some((call_id, &output.body)),
        _ => None,
    }
}

fn response_item_output_success(item: &ResponseItem) -> Option<bool> {
    match item {
        ResponseItem::FunctionCallOutput { output, .. }
        | ResponseItem::CustomToolCallOutput { output, .. } => output.success,
        _ => None,
    }
}

fn textual_output_body_mut(item: &mut ResponseItem) -> Option<(&str, &mut FunctionCallOutputBody)> {
    match item {
        ResponseItem::FunctionCallOutput {
            call_id, output, ..
        }
        | ResponseItem::CustomToolCallOutput {
            call_id, output, ..
        } => Some((call_id.as_str(), &mut output.body)),
        _ => None,
    }
}

fn has_non_text_output(item: &ResponseItem) -> bool {
    let output = match item {
        ResponseItem::FunctionCallOutput { output, .. }
        | ResponseItem::CustomToolCallOutput { output, .. } => output,
        _ => return false,
    };
    let FunctionCallOutputBody::ContentItems(items) = &output.body else {
        return false;
    };
    items.iter().any(|item| !matches!(item, FunctionCallOutputContentItem::InputText { .. }))
}

fn canonical_model_visible_output_text(body: &FunctionCallOutputBody) -> Option<Cow<'_, str>> {
    match body {
        FunctionCallOutputBody::Text(text) => Some(Cow::Borrowed(text)),
        FunctionCallOutputBody::ContentItems(items) => {
            let mut text_items = items.iter().filter_map(|item| match item {
                FunctionCallOutputContentItem::InputText { text } => Some(text.as_str()),
                FunctionCallOutputContentItem::InputImage { .. }
                | FunctionCallOutputContentItem::EncryptedContent { .. } => None,
            });
            let first = text_items.next()?;
            let Some(second) = text_items.next() else {
                return Some(Cow::Borrowed(first));
            };
            let mut joined = String::with_capacity(first.len() + second.len() + 1);
            joined.push_str(first);
            joined.push('\n');
            joined.push_str(second);
            for text in text_items {
                joined.push('\n');
                joined.push_str(text);
            }
            Some(Cow::Owned(joined))
        }
    }
}

/// Replace only text, preserving images and opaque parts in their original order.
pub fn replace_model_visible_output_text(body: &mut FunctionCallOutputBody, replacement: String) {
    match body {
        FunctionCallOutputBody::Text(text) => *text = replacement,
        FunctionCallOutputBody::ContentItems(items) => {
            let mut replacement = Some(replacement);
            items.retain_mut(|item| match item {
                FunctionCallOutputContentItem::InputText { text } => {
                    let Some(replacement) = replacement.take() else {
                        return false;
                    };
                    *text = replacement;
                    true
                }
                FunctionCallOutputContentItem::InputImage { .. }
                | FunctionCallOutputContentItem::EncryptedContent { .. } => true,
            });
        }
    }
}

fn textual_output_identity(item: &ResponseItem) -> Option<(&str, &str)> {
    match item {
        ResponseItem::FunctionCallOutput {
            call_id, output, ..
        }
        | ResponseItem::CustomToolCallOutput {
            call_id, output, ..
        } => model_visible_output_text(&output.body).map(|text| (call_id.as_str(), text)),
        _ => None,
    }
}

fn model_visible_output_text(body: &FunctionCallOutputBody) -> Option<&str> {
    match body {
        FunctionCallOutputBody::Text(text) => Some(text),
        FunctionCallOutputBody::ContentItems(items) => {
            let mut text_items = items.iter().filter_map(|item| match item {
                FunctionCallOutputContentItem::InputText { text } => Some(text.as_str()),
                FunctionCallOutputContentItem::InputImage { .. }
                | FunctionCallOutputContentItem::EncryptedContent { .. } => None,
            });
            let text = text_items.next()?;
            text_items.next().is_none().then_some(text)
        }
    }
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(crate) fn item_call_id(item: &ResponseItem) -> Option<&str> {
    match item {
        ResponseItem::FunctionCall { call_id, .. }
        | ResponseItem::CustomToolCall { call_id, .. }
        | ResponseItem::FunctionCallOutput { call_id, .. }
        | ResponseItem::CustomToolCallOutput { call_id, .. } => Some(call_id),
        ResponseItem::ToolSearchCall {
            call_id: Some(call_id),
            ..
        }
        | ResponseItem::ToolSearchOutput {
            call_id: Some(call_id),
            ..
        } => Some(call_id),
        _ => None,
    }
}

fn output_call_id(item: &ResponseItem) -> Option<&str> {
    match item {
        ResponseItem::FunctionCallOutput { call_id, .. }
        | ResponseItem::CustomToolCallOutput { call_id, .. } => Some(call_id),
        ResponseItem::ToolSearchOutput {
            call_id: Some(call_id),
            ..
        } => Some(call_id),
        _ => None,
    }
}

pub fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

