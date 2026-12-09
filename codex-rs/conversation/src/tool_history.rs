mod persistence;

pub use persistence::ToolHistoryJournalWriter;
pub use persistence::ToolHistoryLoadOutcome;
pub use persistence::archive_operation_attempt;
pub use persistence::load_tool_history_state_for_fork;
pub use persistence::load_tool_history_state_for_initialization;
pub use persistence::persist_tool_history_mutations_with_writer;
pub use persistence::persist_tool_history_state;
pub use persistence::persist_tool_history_state_with_writer;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ops::Deref;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseItem;
use codex_tools::ToolPayload;
use codex_utils_output_truncation::approx_token_count;
use codex_utils_output_truncation::truncate_text_to_token_ceiling;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;

use crate::digest_writer::DigestWriter;
use crate::workspace::SourcePathChangeObservation;
use crate::workspace::WorkspaceEvidenceIdentity;
use codex_tool_artifacts::remint_tool_history_artifact_for_thread;

#[derive(Default)]
struct RetirementCaptureHashes {
    output_text: BTreeMap<usize, String>,
    output_item: BTreeMap<usize, Option<String>>,
}

fn retirement_item_sha256(item: &ResponseItem) -> Option<String> {
    let mut digest = Sha256::new();
    serde_json::to_writer(DigestWriter(&mut digest), item).ok()?;
    Some(hex::encode(digest.finalize()))
}

const RECEIPT_VERSION: u8 = 2;
const LEGACY_RECEIPT_VERSION: u8 = 1;
pub const TOOL_SEARCH_RECEIPT_VERSION: u8 = 3;
const RECEIPT_MAX_TOKENS: usize = 256;
const RECEIPT_DIGEST_TARGET_TOKENS: usize = 96;
pub const COMPACTION_ARTIFACT_PIN_TOKEN_BUDGET: usize = 2_000;
const COMPACTION_ARTIFACT_PIN_MAX_ITEMS: usize = 32;
const MINIMUM_RAW_TOKENS: u64 = 256;
const MINIMUM_SAVED_TOKENS: u64 = 64;
const MINIMUM_RELATIVE_SAVINGS_PERCENT: u64 = 25;

#[derive(Default)]
struct ArtifactReferenceScan {
    candidate_positions: BTreeMap<String, (std::cmp::Reverse<usize>, usize)>,
    additional_references: Vec<AdditionalArtifactReference>,
}

struct AdditionalArtifactReference {
    id: String,
    bytes: Option<serde_json::Value>,
    sha256: Option<serde_json::Value>,
}

impl AdditionalArtifactReference {
    fn pin_value(&self) -> serde_json::Value {
        serde_json::json!({
            "artifact_id": self.id,
            "reference_status": "no_matching_ledger_pin",
            "bytes": self.bytes,
            "sha256": self.sha256,
        })
    }
}

pub struct PreparedArtifactPins {
    pub payload: serde_json::Value,
    // Unadorned candidate values, scoped to this immutable preparation only.
    pub rendered_candidates: BTreeMap<String, serde_json::Value>,
    // Explicit handles without a matching ledger pin still need access checks.
    pub additional_references: Vec<serde_json::Value>,
}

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
pub(crate) struct ToolHistoryReceiptV1 {
    version: u8,
    receipt_id: String,
    call_id: String,
    tool_identity: String,
    semantic_class: String,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    source_dependencies_current: bool,
    digest: String,
    artifact: ReceiptArtifact,
    original: ReceiptOriginalSize,
    retrieval: ReceiptRetrieval,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct ToolHistoryReceiptV2 {
    version: u8,
    receipt_id: String,
    call_id: String,
    tool_identity: String,
    semantic_class: String,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    successful: bool,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    source_dependencies_current: bool,
    digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    evidence: Option<serde_json::Value>,
    artifact_id: String,
    bytes: u64,
    sha256: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(untagged)]
enum ToolHistoryReceipt {
    V2(ToolHistoryReceiptV2),
    V1(ToolHistoryReceiptV1),
}

impl ToolHistoryReceipt {
    fn receipt_id(&self) -> &str {
        match self {
            Self::V2(receipt) => &receipt.receipt_id,
            Self::V1(receipt) => &receipt.receipt_id,
        }
    }

    fn is_valid_for_call(&self, call_id: &str) -> bool {
        match self {
            Self::V2(receipt) => {
                receipt.version == RECEIPT_VERSION
                    && receipt.call_id == call_id
                    && receipt.receipt_id
                        == receipt_id_for(
                            call_id,
                            &receipt.sha256,
                            &receipt.tool_identity,
                            &receipt.semantic_class,
                            receipt.bytes,
                        )
                    && receipt.bytes > 0
                    && !receipt.artifact_id.is_empty()
                    && is_sha256_hex(&receipt.sha256)
                    && !receipt.digest.is_empty()
            }
            Self::V1(receipt) => {
                receipt.version == LEGACY_RECEIPT_VERSION
                    && receipt.call_id == call_id
                    && receipt.receipt_id
                        == receipt_id_for(
                            call_id,
                            &receipt.artifact.sha256,
                            &receipt.tool_identity,
                            &receipt.semantic_class,
                            receipt.original.bytes,
                        )
                    && receipt.artifact.complete
                    && receipt.artifact.byte_start == 0
                    && receipt.artifact.byte_end > 0
                    && receipt.artifact.byte_end == receipt.original.bytes
                    && receipt.original.approximate_tokens > 0
                    && !receipt.artifact.artifact_id.is_empty()
                    && is_sha256_hex(&receipt.artifact.sha256)
                    && !receipt.digest.is_empty()
                    && receipt.retrieval.tool == "read_tool_output"
            }
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ToolSearchReceiptV1 {
    pub version: u8,
    pub receipt_id: String,
    pub call_id: String,
    pub status: String,
    pub execution: String,
    pub arguments: serde_json::Value,
    pub result_set_sha256: String,
    pub result_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub callable_count: Option<usize>,
    pub omitted_result_count: Option<usize>,
    pub complete: bool,
    pub ordered_tool_identities: Vec<String>,
    pub omitted_identity_count: usize,
}

impl ToolSearchReceiptV1 {
    pub fn is_valid(&self, call_id: &str, status: &str, execution: &str) -> bool {
        ((self.version == 2 && self.callable_count.is_none())
            || (self.version == TOOL_SEARCH_RECEIPT_VERSION && self.callable_count.is_some()))
            && self.call_id == call_id
            && self.status == status
            && self.execution == execution
            && is_sha256_hex(&self.result_set_sha256)
            && self.receipt_id
                == tool_search_receipt_id(
                    call_id,
                    status,
                    execution,
                    &self.arguments,
                    &self.result_set_sha256,
                    self.result_count,
                    self.callable_count,
                    self.omitted_result_count,
                    self.complete,
                    self.omitted_identity_count,
                    &self.ordered_tool_identities,
                )
            && self
                .ordered_tool_identities
                .len()
                .checked_add(self.omitted_identity_count)
                .is_some_and(|count| match self.callable_count {
                    Some(expected) => count == expected,
                    None => count <= self.result_count,
                })
            && (!self.complete
                || (status == "completed" && self.omitted_result_count.unwrap_or(0) == 0))
    }
}

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub struct SourceDependencyV1 {
    pub path: String,
    pub recursive: bool,
    // Older records contain only a folded/lossy label. Never promote that
    // label back into an operational locator after restoring history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locator_uri: Option<String>,
}

impl SourceDependencyV1 {
    pub fn new(path: &Path, recursive: bool) -> Self {
        Self {
            path: normalized_source_path(path),
            recursive,
            locator_uri: codex_utils_path_uri::PathUri::from_host_native_path(path)
                .ok()
                .map(|uri| uri.to_string()),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct ReceiptArtifact {
    artifact_id: String,
    byte_start: u64,
    byte_end: u64,
    sha256: String,
    complete: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct ReceiptOriginalSize {
    bytes: u64,
    approximate_tokens: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct ReceiptRetrieval {
    tool: String,
    instruction: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct ToolHistoryArtifactPinV1 {
    version: u8,
    kind: String,
    artifact_id: String,
    bytes: u64,
    sha256: String,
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

#[derive(Clone, Debug)]
struct CheckpointPin {
    text: String,
    estimated_tokens: usize,
    model_tokens: usize,
}

fn qualify_stale_pin(text: &str) -> Option<String> {
    let mut pin = serde_json::from_str::<serde_json::Value>(text).ok()?;
    let fields = pin.as_object_mut()?;
    if fields.get("source_dependencies_current") == Some(&serde_json::Value::Bool(false)) {
        return None;
    }
    fields.insert("source_dependencies_current".into(), false.into());
    serde_json::to_string(&pin).ok()
}

impl CheckpointPin {
    fn new(text: String) -> Self {
        Self {
            estimated_tokens: approx_token_count(&text),
            model_tokens: codex_utils_output_truncation::model_token_count(&text),
            text,
        }
    }
}

#[derive(Clone, Debug)]
struct CheckpointPins {
    original_model_tokens: usize,
    base: CheckpointPin,
    enriched: Option<CheckpointPin>,
    stale_base: CheckpointPin,
    stale_enriched: Option<CheckpointPin>,
}

struct CheckpointArgument<'a> {
    index: usize,
    original: &'a str,
    sha256: String,
    stub: String,
    original_tokens: usize,
    stub_tokens: usize,
    estimated_savings: usize,
}

struct CheckpointRewrite<'a> {
    pin: &'a CheckpointPin,
    argument: Option<CheckpointArgument<'a>>,
    original_tokens: usize,
    replacement_tokens: usize,
    saved_tokens_estimate: u64,
}

impl CheckpointRewrite<'_> {
    fn evidence(&self) -> serde_json::Value {
        serde_json::json!({
            "original_tokens": self.original_tokens,
            "replacement_tokens": self.replacement_tokens,
            "saved_tokens_estimate": self.saved_tokens_estimate,
            "arguments": self.argument.as_ref().map(|argument| serde_json::json!({
                "original_sha256": argument.sha256,
                "original_bytes": argument.original.len(),
                "stub_sha256": sha256(argument.stub.as_bytes()),
                "stub_bytes": argument.stub.len(),
            })),
        })
    }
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

    fn artifact_pin_value(&self) -> Option<serde_json::Value> {
        if !self.artifact_pin_available() {
            return None;
        }
        let value = serde_json::from_str::<serde_json::Value>(self.bounded_model_output.as_str()).ok();
        Some(serde_json::json!({
            "version": 1,
            "kind": "tool_history_artifact_pin",
            "call_id": self.call_id,
            "tool_identity": self.tool_identity,
            "semantic_class": self.semantic_class,
            "successful": self.successful,

            "digest": truncate_text_to_token_ceiling(&self.receipt_digest_input(value.as_ref()), RECEIPT_DIGEST_TARGET_TOKENS),
            "evidence": self.receipt_evidence(value.as_ref()),
            "artifact_id": self.artifact_id,
            "bytes": self.artifact_bytes,
            "sha256": self.artifact_sha256,
            "retrieval": {
                "tool": "read_tool_output",
                "instruction": "search lines bytes section json_pointer; continuation or child_selectors"
            }
        }))
    }

    fn artifact_pin_available(&self) -> bool {
        self.complete && self.projection_eligible
    }

    fn refresh_derived(&mut self) {
        let receipt_id = receipt_id_for(
            &self.call_id,
            &self.artifact_sha256,
            &self.tool_identity,
            &self.semantic_class,
            self.artifact_bytes,
        );
        let bounded_model_output_sha256 = sha256(self.bounded_model_output.as_bytes());
        let bounded_model_output_tokens =
            u64::try_from(approx_token_count(self.bounded_model_output.as_str())).unwrap_or(u64::MAX);
        let (receipt, receipt_tokens) = self
            .fit_receipt(&receipt_id)
            .map_or((None, 0), |(receipt, tokens)| (Some(Arc::from(receipt)), tokens));
        self.derived = ToolHistoryCandidateDerived {
            receipt_id,
            bounded_model_output_sha256,
            bounded_model_output_tokens,
            receipt,
            receipt_tokens,
            checkpoint_pin: std::sync::OnceLock::new(),
        };
    }

    fn refresh_receipt_after_source_invalidation(&mut self) {
        if self.derived.receipt_id.is_empty() {
            // Journal construction can defer the initial derivation.
            self.refresh_derived();
        } else if self.derived.receipt.is_some() {
            // A stale receipt is strictly larger than its current form, so
            // only refit if there was a fitting receipt before invalidation.
            // The cached checkpoint body is freshness-independent. The
            // compaction sidecar adds its freshness qualification separately.
            let (receipt, receipt_tokens) = self
                .fit_receipt(&self.derived.receipt_id)
                .map_or((None, 0), |(receipt, tokens)| (Some(Arc::from(receipt)), tokens));
            self.derived.receipt = receipt;
            self.derived.receipt_tokens = receipt_tokens;
        }
    }

    /// A checkpoint describes what survived, not whether the task no longer
    /// needs it. Keep producer assertions separate from runtime eligibility.
    fn checkpoint_preservation(&self, pin: &CheckpointPin) -> serde_json::Value {
        let pin_sha256 = sha256(pin.text.as_bytes());
        let pin = serde_json::from_str::<serde_json::Value>(&pin.text).ok();
        let output = serde_json::from_str::<serde_json::Value>(self.bounded_model_output.as_str()).ok();
        let notes = ["decision", "conclusion", "qualifications", "uncertainty", "unresolved_dependencies"]
            .into_iter().filter_map(|key| {
                let value = output.as_ref()?.get(key)?;
                // Never truncate a qualification into an apparently complete
                // assertion. Large notes retain their exact artifact route.
                let inline = serde_json::to_vec(value).ok()?.len() <= 1024;
                Some(serde_json::json!({"field":key, "inline_complete":inline,
                    "value":inline.then_some(value)}))
            }).collect::<Vec<_>>();
        serde_json::json!({
            "pin":pin,
            "pin_sha256":pin_sha256,
            "producer_notes":notes,
            "producer_notes_scope":"quoted producer assertions; not verified conclusions or completion",
            "semantic_conclusion":{"status":"not_recorded"},
            "unresolved_task_dependencies":{"status":"not_recorded"},
            "qualifications":{
                "digest":"bounded producer excerpt, not a semantic summary",
                "source_dependencies_current":self.source_dependencies_current,
                "source_dependencies":self.source_dependencies,
                "consumption":"historical provider exposure, not review or future irrelevance",
            },
            "recovery":{"tool":"read_tool_output", "arguments":{
                "artifact_id":self.artifact_id,
                "selectors":[{"kind":"bytes", "start":0, "end":self.artifact_bytes}],
            }},
        })
    }

    fn fit_receipt(&self, receipt_id: &str) -> Option<(String, u64)> {
        if !self.complete || !self.projection_eligible {
            return None;
        }
        let value = serde_json::from_str::<serde_json::Value>(self.bounded_model_output.as_str()).ok();
        let mut receipt = ToolHistoryReceiptV2 {
            version: RECEIPT_VERSION,
            receipt_id: receipt_id.to_string(),
            call_id: self.call_id.clone(),
            tool_identity: self.tool_identity.clone(),
            semantic_class: self.semantic_class.clone(),
            successful: self.successful,
            source_dependencies_current: self.source_dependencies_current,
            digest: String::new(),
            evidence: self.receipt_evidence(value.as_ref()),
            artifact_id: self.artifact_id.clone(),
            bytes: self.artifact_bytes,
            sha256: self.artifact_sha256.clone(),
        };
        let digest_input = self.receipt_digest_input(value.as_ref());
        let mut digest_limit = RECEIPT_DIGEST_TARGET_TOKENS;
        while digest_limit > 0 {
            receipt.digest = truncate_text_to_token_ceiling(&digest_input, digest_limit);
            if receipt.digest.is_empty() {
                return None;
            }
            if !self.source_dependencies_current {
                receipt.digest = format!(
                    "STALE: historical snapshot only; revalidate before using as current evidence. {}",
                    receipt.digest
                );
            }
            let rendered = serde_json::to_string(&receipt).ok()?;
            let receipt_tokens = u64::try_from(approx_token_count(&rendered)).unwrap_or(u64::MAX);
            if receipt_tokens <= RECEIPT_MAX_TOKENS as u64 {
                return Some((rendered, receipt_tokens));
            }
            if digest_limit == RECEIPT_DIGEST_TARGET_TOKENS {
                // The estimate prices serialized bytes. Exclude only the
                // encoded digest content (not its quotes) to price the fixed
                // evidence exactly, including escapes and non-ASCII text.
                let digest_bytes = serde_json::to_string(&receipt.digest).ok()?.len() - 2;
                let minimum_bytes = rendered.len() - digest_bytes + 1;
                if codex_utils_string::TokenCountEstimate::from_byte_count(minimum_bytes).tokens()
                    > RECEIPT_MAX_TOKENS
                {
                    return None;
                }
            }
            // Preserve a useful digest at the 256-token envelope boundary.
            // A 32-token decrement could jump from an oversized 32-token
            // digest directly to an empty one even when a 16-token digest fit.
            digest_limit = digest_limit.saturating_sub(16);
        }
        None
    }

    fn receipt_evidence(&self, value: Option<&serde_json::Value>) -> Option<serde_json::Value> {
        if !matches!(
            self.tool_identity.rsplit('.').next(),
            Some(
                "read_file"
                    | "read_tool_output"
                    | "list_files"
                    | "exec_command"
                    | "shell_command"
                    | "write_stdin"
            )
        ) {
            return None;
        }
        let value = value?;
        let mut fields = if matches!(
            self.tool_identity.rsplit('.').next(),
            Some("read_file" | "read_tool_output")
        ) {
            match compact_read_evidence(value) {
                serde_json::Value::Object(fields) => fields,
                _ => serde_json::Map::new(),
            }
        } else {
            serde_json::Map::new()
        };
        // Exact producer-owned relationships, independent of excerpt position.
        // If these cannot fit a receipt, leave the richer representation intact.
        for key in [
            "path",
            "environment_id",
            "source_sha256",
            "canonical_sha256",
            "source_encoding",
            "source_bytes",
            "selector_encoding",
            "selector_coordinate_space",
            "scope",
            "cwd",
            "workdir",
            "command",
            "cmd",
            "outcome",
            "exit_code",
            "status",
            "complete",
            "file_complete",
            "coverage_complete",
            "selection_status",
            "unavailable_ranges",
            "continuation",
            "continuation_stop",
            "recovery_selector",
            "error",
            "errors",
            "diagnostics",
            "selector_errors",
        ] {
            if let Some(detail) = value.get(key) {
                fields.insert(key.into(), detail.clone());
            }
        }
        if let Some(results) = value["results"].as_array() {
            fields.insert(
                "results".into(),
                results
                    .iter()
                    .map(|result| {
                        let mut selected = serde_json::Map::new();
                        for key in [
                            "selector",
                            "status",
                            "complete",
                            "canonical_range",
                            "message",
                            "continuation",
                            "child_selectors",
                        ] {
                            if let Some(detail) = result.get(key) {
                                selected.insert(key.into(), detail.clone());
                            }
                        }
                        serde_json::Value::Object(selected)
                    })
                    .collect::<Vec<_>>()
                    .into(),
            );
        }
        if !self.source_dependencies.is_empty() {
            fields.insert(
                "source_dependencies".into(),
                // The lossless locator is durable internal evidence, not an
                // extra copy of every pathname in model-visible receipts.
                self.source_dependencies
                    .iter()
                    .map(|dependency| {
                        serde_json::json!({
                            "path": dependency.path,
                            "recursive": dependency.recursive,
                        })
                    })
                    .collect::<Vec<_>>()
                    .into(),
            );
        }
        (!fields.is_empty()).then(|| fields.into())
    }

    fn receipt_digest_input(&self, value: Option<&serde_json::Value>) -> String {
        let mut facts = Vec::new();
        if let Some(value) = value {
            // Producer-owned diagnostic and selection fields outrank positional
            // prose. This is an exact projection, not a generated summary.
            for key in [
                "error",
                "errors",
                "diagnostics",
                "selector_errors",
                "continuation_stop",
            ] {
                if let Some(detail) = value.get(key).filter(|detail| !detail.is_null()) {
                    facts.push(format!("{key}: {detail}"));
                }
            }
            for result in value["results"].as_array().into_iter().flatten() {
                if result.get("status").is_some_and(|status| status != "ok") {
                    facts.push(
                        serde_json::json!({"selector":result["selector"],
                        "status":result["status"], "message":result["message"]})
                        .to_string(),
                    );
                }
            }
            if facts.is_empty()
                && matches!(
                    self.tool_identity.rsplit('.').next(),
                    Some("read_file" | "read_tool_output")
                )
                && let Some(text) = value["results"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|result| result["status"] == "ok")
                    .flat_map(|result| {
                        std::iter::once(result).chain(
                            result["value"]["hydrated_ranges"]
                                .as_array()
                                .into_iter()
                                .flatten(),
                        )
                    })
                    .filter_map(|result| result["text"].as_str())
                    .find(|text| !text.is_empty())
            {
                // Exact excerpt, not a summary or a claim about the whole file.
                // Completeness and selectors already belong to receipt_evidence.
                // Bound the borrowed prefix before the existing outer receipt
                // truncation; do not scan/truncate the full source twice.
                let end =
                    text.floor_char_boundary(RECEIPT_DIGEST_TARGET_TOKENS.saturating_sub(8) * 4);
                return format!("Partial source excerpt:\n{}", &text[..end]);
            }
        }
        if matches!(
            self.tool_identity.rsplit('.').next(),
            Some("exec_command" | "shell_command" | "shell" | "write_stdin" | "exec" | "wait")
        ) {
            let output = value
                .as_ref()
                .and_then(|value| value.get("output").and_then(serde_json::Value::as_str))
                .unwrap_or(self.bounded_model_output.as_str());
            let mut lines = output.lines();
            let mut head_tokens = 0usize;
            while let Some(line) = lines.next() {
                if codex_command_analysis::shell_output_summary::is_critical_output_line(line) {
                    let group = std::iter::once(line)
                        .chain(
                            lines
                                .by_ref()
                                .take(codex_command_analysis::shell_output_summary::FOCUS_CONTEXT_LINES),
                        )
                        .collect::<Vec<_>>()
                        .join("\n");
                    head_tokens = head_tokens.saturating_add(approx_token_count(&group).max(1));
                    facts.push(group);
                    if head_tokens >= RECEIPT_DIGEST_TARGET_TOKENS / 2 {
                        break;
                    }
                }
            }
            // Spend the existing digest budget on both ends, not a fixed number
            // of diagnostics. Small groups must not strand available space.
            // Walking the remaining iterator backwards neither rescans the prefix nor
            // allocates the intervening log, and keeps terminal causes visible.
            let mut tail = Vec::new();
            let mut tail_tokens = 0usize;
            let mut context = std::collections::VecDeque::new();
            while let Some(line) = lines.next_back() {
                if codex_command_analysis::shell_output_summary::is_critical_output_line(line) {
                    let mut group = vec![line];
                    group.extend(context.iter().copied());
                    let group = group.join("\n");
                    tail_tokens = tail_tokens.saturating_add(approx_token_count(&group).max(1));
                    tail.push(group);
                    if tail_tokens >= RECEIPT_DIGEST_TARGET_TOKENS / 2 {
                        break;
                    }
                }
                context.push_front(line);
                context.truncate(codex_command_analysis::shell_output_summary::FOCUS_CONTEXT_LINES);
            }
            facts.extend(tail.into_iter().rev());
        }
        if let Some(value) = &value {
            for key in [
                "outcome",
                "exit_code",
                "timed_out",
                "selection_status",
                "status",
                "complete",
                "file_complete",
            ] {
                if let Some(detail) = value.get(key).filter(|detail| !detail.is_null()) {
                    facts.push(format!("{key}: {detail}"));
                }
            }
        }
        if facts.is_empty() {
            self.bounded_model_output.as_ref().clone()
        } else {
            facts.join("\n")
        }
    }

    fn matches_parsed_receipt(&self, receipt: &ToolHistoryReceipt) -> bool {
        match receipt {
            ToolHistoryReceipt::V2(receipt) => {
                receipt.version == RECEIPT_VERSION
                    && receipt.call_id == self.call_id
                    && receipt.receipt_id == self.derived.receipt_id
                    && receipt.tool_identity == self.tool_identity
                    && receipt.semantic_class == self.semantic_class
                    && receipt.source_dependencies_current == self.source_dependencies_current
                    && receipt.artifact_id == self.artifact_id
                    && receipt.sha256 == self.artifact_sha256
                    && receipt.bytes == self.artifact_bytes
                    && self.complete
            }
            ToolHistoryReceipt::V1(receipt) => {
                receipt.version == LEGACY_RECEIPT_VERSION
                    && receipt.call_id == self.call_id
                    && receipt.receipt_id == self.derived.receipt_id
                    && receipt.tool_identity == self.tool_identity
                    && receipt.semantic_class == self.semantic_class
                    && receipt.source_dependencies_current == self.source_dependencies_current
                    && receipt.artifact.artifact_id == self.artifact_id
                    && receipt.artifact.sha256 == self.artifact_sha256
                    && receipt.artifact.byte_start == 0
                    && receipt.artifact.byte_end == self.artifact_bytes
                    && receipt.artifact.complete == self.complete
            }
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ToolHistorySubstitution {
    pub item_index: usize,
    pub call_id: String,
    pub bounded_output_sha256: String,
    pub receipt_id: String,
    pub substituted_output_sha256: String,
}

/// The projection sent in the previous sampling request, keyed by the prepared
/// (pre-projection) items it was computed from. Later requests, including a new
/// user turn's, extend it instead of recomputing it; see
/// [`ToolHistoryState::project_continuation_with_workspace_cache`].
#[derive(Clone, Debug)]
pub struct SamplingProjectionAnchor {
    pub prepared_items: Arc<[ResponseItem]>,
    pub projection: ToolHistoryProjection,
}

#[derive(Clone, Debug, Default)]
pub struct ToolHistoryProjection {
    pub items: Arc<[ResponseItem]>,
    pub unreplaced_items: Arc<[ResponseItem]>,
    pub substitutions: Arc<[ToolHistorySubstitution]>,
}

#[derive(Clone, Debug)]
enum ProjectedResponseItems {
    Shared(Arc<[ResponseItem]>),
    Owned(Vec<ResponseItem>),
}

impl ProjectedResponseItems {
    fn make_owned(&mut self) -> &mut Vec<ResponseItem> {
        if let Self::Shared(items) = self {
            *self = Self::Owned(items.to_vec());
        }
        match self {
            Self::Shared(_) => unreachable!("shared projection should have been materialized"),
            Self::Owned(items) => items,
        }
    }

    fn into_shared(self) -> Arc<[ResponseItem]> {
        match self {
            Self::Shared(items) => items,
            Self::Owned(items) => items.into(),
        }
    }
}

impl Deref for ProjectedResponseItems {
    type Target = [ResponseItem];

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Shared(items) => items,
            Self::Owned(items) => items,
        }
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
    /// Current runtimes record completed code-mode carriers that authoritatively
    /// contained no workspace-observing nested calls. Absence remains unknown
    /// for legacy ledgers and therefore fails closed.
    #[serde(default)]
    non_workspace_code_mode_calls: BTreeSet<String>,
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
    #[serde(default)]
    source_path_observations: Vec<SourcePathChangeObservation>,
    // Recorded paths are attribution, not necessarily an exhaustive input set.
    #[serde(default)]
    source_scope_complete: bool,
    // Older argv parsers could omit grep inputs while claiming complete scope.
    #[serde(default)]
    source_scope_version: u8,
    #[serde(default = "default_true")]
    source_dependencies_current: bool,
}



impl WorkspaceEvidenceObservation {
    fn has_complete_source_scope(&self) -> bool {
        self.source_scope_complete && self.source_scope_version == 2
    }

    pub fn from_response_item_with_freshness(
        revision: Option<WorkspaceEvidenceIdentity>,
        item: &ResponseItem,
        source_dependencies: BTreeSet<SourceDependencyV1>,
        source_dependencies_current: bool,
    ) -> Option<Self> {
        let source_dependencies_current = source_dependencies_current
            && source_dependencies
                .iter()
                .all(|dependency| dependency.locator_uri.is_some())
            && revision
                .as_ref()
                .is_none_or(|identity| !identity.unavailable);
        let (call_id, output) = canonical_textual_output_identity(item)?;
        Some(Self {
            call_id: call_id.to_string(),
            output_sha256: sha256(output.as_bytes()),
            successful: response_item_output_success(item) != Some(false),
            revision,
            source_dependencies,
            source_path_observations: Vec::new(),
            source_scope_complete: false,
            source_scope_version: 2,
            source_dependencies_current,
        })
    }

    pub fn with_source_scope_complete(mut self, complete: bool) -> Self {
        self.source_scope_complete = complete;
        self.source_scope_version = 2;
        self
    }

    pub fn with_source_path_observations(
        mut self,
        source_path_observations: Vec<SourcePathChangeObservation>,
    ) -> Self {
        self.source_path_observations = source_path_observations;
        self
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolHistoryMutation {
    RecordOperationAttempt {
        attempt: Box<crate::operation_history::OperationAttempt>,
    },
    RegisterArtifactDirectory {
        artifact_id: String,
        members: BTreeSet<String>,
    },
    RecordArtifactRecovery {
        artifact_id: String,
        recovery_call_id: String,
        selectors: Vec<serde_json::Value>,
    },
    MarkArtifactRecovered {
        artifact_id: String,
    },
    RegisterArtifactOrigin {
        artifact_id: String,
        call_id: String,
        bytes: u64,
        sha256: String,
    },
    BindSourceInspectionOrigin {
        artifact_id: String,
        call_id: String,
        bytes: u64,
        sha256: String,
        source: SourceInspectionOrigin,
    },
    RegisterCandidate {
        // Boxed: a candidate is far larger than every other mutation.
        candidate: Box<ToolHistoryCandidate>,
    },
    RegisterWorkspaceEvidence {
        observation: WorkspaceEvidenceObservation,
    },
    RegisterNonWorkspaceCodeModeCall {
        call_id: String,
    },
    RegisterCodeModeNestedEvidence {
        parent_call_id: String,
        call_id: String,
        output: String,
    },
    InvalidateSourceDependencies {
        affected_paths: Option<BTreeSet<PathBuf>>,
        current_workspace_identity: Option<WorkspaceEvidenceIdentity>,
        excluded_call_ids: BTreeSet<String>,
    },
    MarkConsumed {
        call_ids: BTreeSet<String>,
        generation: ModelGenerationId,
        // Omitted when empty so records written before the exposure ledger
        // existed keep their journal checksums.
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        exposed_representations: BTreeMap<String, ExposedRepresentation>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        retired_failure_pins: BTreeMap<String, RetiredFailurePin>,
    },
}

impl ToolHistoryMutation {
    pub fn apply(&self, state: &mut ToolHistoryState) -> bool {
        match self {
            Self::RecordOperationAttempt { attempt } => {
                let recorded = state
                    .operation_attempts
                    .entry(attempt.operation.clone())
                    .or_default()
                    .record(attempt);
                if recorded && attempt.has_process_collection() {
                    for (operation, history) in &mut state.operation_attempts {
                        history.resolve_process_collection(operation, attempt);
                    }
                }
                recorded
            }
            Self::BindSourceInspectionOrigin {
                artifact_id,
                call_id,
                bytes,
                sha256,
                source,
            } => {
                let Some(origin) = state.internal_artifact_origins.get_mut(artifact_id) else {
                    return false;
                };
                if &origin.0 != call_id
                    || &origin.1 != bytes
                    || &origin.2 != sha256
                    || origin.3.is_some()
                    || source.environment_id.is_empty()
                    || source.canonical_uri.is_empty()
                {
                    return false;
                }
                origin.3 = Some(source.clone());
                true
            }
            Self::RegisterArtifactDirectory {
                artifact_id,
                members,
            } => {
                if !state
                    .internal_artifact_origins
                    .get(artifact_id)
                    .is_some_and(|ArtifactOrigin(source, _, _, _)| {
                        source == "context:artifact_directory"
                    })
                {
                    return false;
                }
                state
                    .artifact_directory_members
                    .insert(artifact_id.clone(), members.clone())
                    .as_ref()
                    != Some(members)
            }
            Self::RecordArtifactRecovery {
                artifact_id,
                recovery_call_id,
                selectors,
            } => {
                let Some(origin) = state.artifact_call_ids.get(artifact_id) else {
                    return false;
                };
                let inspection_bound = state.internal_artifact_origins.get(artifact_id)
                    .is_some_and(|origin| origin.3.is_some());
                let mut changed = state.recovered_call_ids.insert(origin.clone());
                changed |= state.recovered_call_ids.insert(recovery_call_id.clone());
                if let Some((bytes, sha256)) = state.artifact_identity(artifact_id) {
                    let sha256 = sha256.to_owned();
                    let coverage = state.recovered_artifacts.entry(artifact_id.clone())
                        .or_insert_with(|| RecoveredArtifactCoverage {
                            bytes, sha256: sha256.clone(), selectors: Vec::new(),
                            legacy_selectors_saturated: Some(false),
                            source_inspection_selectors: Vec::new(),
                        });
                    if coverage.bytes == bytes && coverage.sha256 == sha256 {
                        if coverage.legacy_selectors_saturated.is_none() {
                            coverage.legacy_selectors_saturated = Some(coverage.selectors.len() >= 64);
                            changed = true;
                        }
                        let previous = coverage.selectors.clone();
                        merge_recovered_selectors(&mut coverage.selectors, selectors);
                        changed |= coverage.selectors != previous;
                        if inspection_bound {
                            let acquired = selectors.iter()
                                .filter(|selector| selector["source_inspection"] != false)
                                .cloned().collect::<Vec<_>>();
                            let previous = coverage.source_inspection_selectors.clone();
                            merge_recovered_selectors(&mut coverage.source_inspection_selectors, &acquired);
                            changed |= coverage.source_inspection_selectors != previous;
                        }
                    }
                }
                changed
            }
            Self::MarkArtifactRecovered { artifact_id } => {
                let Some(call_id) = state.artifact_call_ids.get(artifact_id) else {
                    return false;
                };
                state.recovered_call_ids.insert(call_id.clone())
            }
            Self::RegisterArtifactOrigin {
                artifact_id,
                call_id,
                bytes,
                sha256,
            } => {
                // Artifact identity includes its observation, not just bytes.
                // Never reattribute an already published recovery handle.
                if state.internal_artifact_origins.contains_key(artifact_id)
                    || state
                        .artifact_call_ids
                        .get(artifact_id)
                        .is_some_and(|origin| origin != call_id)
                {
                    return false;
                }
                state.internal_artifact_origins.insert(
                    artifact_id.clone(),
                    ArtifactOrigin(call_id.clone(), *bytes, sha256.clone(), None),
                );
                state
                    .artifact_call_ids
                    .insert(artifact_id.clone(), call_id.clone());
                true
            }
            Self::RegisterCandidate { candidate } => {
                state.register_candidate((**candidate).clone(), true)
            }
            Self::RegisterWorkspaceEvidence { observation } => {
                state.register_workspace_evidence_if_changed(observation.clone())
            }
            Self::RegisterNonWorkspaceCodeModeCall { call_id } => {
                state.register_non_workspace_code_mode_call_if_changed(call_id.clone())
            }
            Self::RegisterCodeModeNestedEvidence {
                parent_call_id,
                call_id,
                output,
            } => {
                let Some(observation) = state.workspace_evidence.get(call_id) else {
                    return false;
                };
                // An opaque command has no independently checkable source scope.
                // Large results arrive as exact artifact pins, keeping each ledger
                // entry bounded without discarding independently scoped evidence.
                if !observation.successful
                    || observation.source_dependencies.is_empty()
                    || output.len() > 4_096
                {
                    return false;
                }
                let results = state
                    .code_mode_nested_evidence
                    .entry(parent_call_id.clone())
                    .or_default();
                if results.contains_key(call_id) {
                    return false;
                }
                results.insert(
                    call_id.clone(),
                    NestedWorkspaceEvidence {
                        observation: observation.clone(),
                        output: output.clone(),
                    },
                );
                if let Some(candidate) = state.candidates.get_mut(parent_call_id) {
                    candidate.derived.checkpoint_pin.take();
                }
                // A delayed nested read can already be stale when its carrier
                // was registered. Never let the carrier re-certify those bytes.
                if !observation.source_dependencies_current
                    && let Some(parent) = state.workspace_evidence.get_mut(parent_call_id)
                {
                    parent.source_dependencies_current = false;
                }
                true
            }
            Self::InvalidateSourceDependencies {
                affected_paths,
                current_workspace_identity,
                excluded_call_ids,
            } => state.invalidate_source_dependencies_excluding_call_ids(
                affected_paths.as_ref(),
                current_workspace_identity.as_ref(),
                excluded_call_ids,
            ),
            Self::MarkConsumed {
                call_ids,
                generation,
                exposed_representations,
                retired_failure_pins,
            } => {
                let consumed = state.mark_call_ids_consumed(call_ids, generation);
                let exposed = state.record_exposed_representations(exposed_representations);
                let failure_pins = state.record_retired_failure_pins(retired_failure_pins);
                consumed || exposed || failure_pins
            }
        }
    }
}

pub fn phase_checkpoint_ids(item: &ResponseItem) -> Option<Vec<String>> {
    Some(
        phase_checkpoint_payload(item)?["receipts"]
            .as_object()?
            .keys()
            .cloned()
            .collect(),
    )
}

/// Source of the checkpoints the runtime records under context pressure. They
/// retire evidence exactly like explicit checkpoints, whose projection keys on
/// the receipt IDs alone, but carry no assistant conclusions.
const PRESSURE_RETIREMENT_SOURCE: &str = "context_pressure";
/// S16/AT03: only arguments larger than this are evicted with their retired output.
const ARGUMENT_STUB_MIN_BYTES: usize = 1024;

/// Why the runtime retired consumed tool results. Recorded in the checkpoint
/// so a rollout can distinguish triggers without inferring them from the
/// reason of the request that follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PressureRetirementTrigger {
    /// Below the automatic-compaction limit, once re-sending the results had
    /// cost more than the cache miss retiring them causes.
    Proactive,
    /// At the automatic-compaction limit, instead of an LLM summary.
    ContextLimit,
    /// At a large model switch, before replaying history to the new model.
    ModelSwitch,
}

impl PressureRetirementTrigger {
    fn as_str(self) -> &'static str {
        match self {
            Self::Proactive => "proactive",
            Self::ContextLimit => "context_limit",
            Self::ModelSwitch => "model_switch",
        }
    }
}

pub fn pressure_retirement_checkpoint(
    call_ids: &[String],
    trigger: PressureRetirementTrigger,
    lifecycle: serde_json::Value,
) -> ResponseItem {
    let receipts = call_ids
        .iter()
        .map(|call_id| (call_id.clone(), serde_json::json!({"via": "call_id_lookup"})))
        .collect::<serde_json::Map<_, _>>();
    let budget_rule = match trigger {
        PressureRetirementTrigger::ModelSwitch => "Routine recoverable model-switch retirement is uncounted. The sampling budget notice reports the authoritative count.",
        _ => "Routine recoverable retirement (proactive or context_limit) is uncounted. Only compaction/summarization or retirement beyond kept generations spends a spawned agent context event; the sampling budget notice reports its authoritative count.",
    };
    let payload = serde_json::json!({
        "source": PRESSURE_RETIREMENT_SOURCE,
        "trigger": trigger.as_str(),
        "lifecycle": lifecycle,
        "recovery_lookup": {"tool": "read_file", "path": "context:resume-state",
            "filter_field": "resume_filter.call_id", "key_source": "receipts object key",
            "scope": "lookup keys, not independently authenticated artifact or semantic-review receipts"},
        "note": "The runtime retired consumed tool results to exact recovery pins. Receipts below name call lookup keys, not artifact identities. Use their filtered resume-state route; missing durable evidence remains explicitly unresolved. Retirement is not semantic review or task completion.",
        "budget_rule": budget_rule,
        "receipts": receipts,
    });
    ResponseItem::Message {
        id: None,
        role: "developer".to_string(),
        content: vec![codex_protocol::models::ContentItem::InputText {
            text: format!("<completed_phase_checkpoint>\n{payload}\n</completed_phase_checkpoint>"),
        }],
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    }
}

/// Recovery guidance quotes the last checkpoint as assistant notes; a
/// runtime retirement list is not one.
pub fn is_pressure_retirement_checkpoint_text(text: &str) -> bool {
    pressure_retirement_payload(text).is_some()
}

/// A model switch retires only tool output, not older reasoning.
pub(crate) fn pressure_reasoning_receipts(text: &str) -> Option<Vec<serde_json::Value>> {
    let mut payload = pressure_retirement_payload(text)?;
    if payload["trigger"] == PressureRetirementTrigger::ModelSwitch.as_str() {
        return None;
    }
    match payload.get_mut("lifecycle")?.get_mut("retired_reasoning")?.take() {
        serde_json::Value::Array(proofs) => Some(proofs),
        _ => None,
    }
}

fn pressure_retirement_payload(text: &str) -> Option<serde_json::Value> {
    let body = text.strip_prefix("<completed_phase_checkpoint>\n")?
        .strip_suffix("\n</completed_phase_checkpoint>")?;
    serde_json::from_str::<serde_json::Value>(body).ok()
        .filter(|payload| payload["source"] == PRESSURE_RETIREMENT_SOURCE)
}

/// Count delivered payloads, including partial search pages; coordinates or
/// retained recovery addresses alone do not establish obtained coverage.
fn collect_obtained_read_ranges(
    value: &serde_json::Value,
    size: u64,
    ranges: &mut Vec<(u64, u64)>,
) {
    for range in value["delivered_ranges"].as_array().into_iter().flatten() {
        if let (Some(start), Some(end)) = (range[0].as_u64(), range[1].as_u64())
            && start <= end
            && end <= size
        {
            ranges.push((start, end));
        }
    }
    for result in value["results"].as_array().into_iter().flatten() {
        if result["status"] != "ok" {
            continue;
        }
        let selected = std::iter::once(result).chain(
            result["value"]["hydrated_ranges"]
                .as_array()
                .into_iter()
                .flatten(),
        );
        for part in selected {
            let range = &part["canonical_range"];
            if let (Some(start), Some(end)) = (range["start"].as_u64(), range["end"].as_u64())
                && start <= end
                && end <= size
                && (part["text"]
                    .as_str()
                    .is_some_and(|text| text.len() as u64 == end - start)
                    || (part["data_base64"].is_string()
                        && part["exact_bytes"].as_u64() == Some(end - start))
                    || part["data_hex"].as_str().is_some_and(|hex| {
                        (end - start).checked_mul(2) == Some(hex.len() as u64)
                            && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
                    }))
            {
                ranges.push((start, end));
            }
        }
    }
}

/// Bind acquisition to its source revision and resolved selections without
/// retaining payloads. Delivery, retention and whole-file coverage stay distinct;
/// none of these fields certifies semantic examination.
pub fn compact_read_evidence(value: &serde_json::Value) -> serde_json::Value {
    let mut pin = serde_json::Map::new();
    for key in [
        "path",
        "environment_id",
        "canonical_uri",
        "source_sha256",
        "canonical_sha256",
        "source_encoding",
        "source_bytes",
        "selector_encoding",
        "selector_coordinate_space",
        "canonical_bytes",
        "git_source",
        "read_mode",
        "file_revision",
        "file_bytes",
        "artifact_id",
        "retained_bytes",
        "retained_artifact_complete",
        "complete",
        "delivered_selection_complete",
        "selection_status",
        "file_complete",
        "selector_bindings",
        "selector_errors",
        "selector_bindings_omitted",
        "selector_errors_omitted",
        "continuation",
        "continuation_stop",
        "range_recovery",
    ] {
        if let Some(value) = value.get(key) {
            pin.insert(key.into(), value.clone());
        }
    }
    let mut ranges = Vec::new();
    collect_obtained_read_ranges(
        value,
        value["canonical_bytes"]
            .as_u64()
            .or_else(|| value["file_bytes"].as_u64())
            .unwrap_or(0),
        &mut ranges,
    );
    ranges.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut().filter(|last| start <= last.1) {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    pin.insert(
        "coverage_history_complete".into(),
        serde_json::json!(value["coverage_history_complete"] != false && merged.len() <= 64),
    );
    merged.truncate(64);
    pin.insert("delivered_ranges".into(), serde_json::json!(merged));
    if let Some(results) = value["results"].as_array() {
        pin.insert(
            "results".into(),
            results
                .iter()
                .map(|result| {
                    let mut selected = serde_json::Map::new();
                    for key in [
                        "selector",
                        "status",
                        "complete",
                        "canonical_range",
                        "continuation",
                        "child_selectors",
                    ] {
                        if let Some(detail) = result.get(key) {
                            selected.insert(key.into(), detail.clone());
                        }
                    }
                    serde_json::Value::Object(selected)
                })
                .collect::<Vec<_>>()
                .into(),
        );
    }
    pin.insert("historical_source".into(), true.into());
    if value["artifact_id"].is_string() {
        pin.insert("recovery_tool".into(), "read_tool_output".into());
    }
    serde_json::Value::Object(pin)
}

fn phase_checkpoint_payload(item: &ResponseItem) -> Option<serde_json::Value> {
    let ResponseItem::Message { role, content, .. } = item else {
        return None;
    };
    if role != "developer" {
        return None;
    }
    content.iter().find_map(|part| {
        let codex_protocol::models::ContentItem::InputText { text } = part else {
            return None;
        };
        let body = text
            .strip_prefix("<completed_phase_checkpoint>\n")?
            .strip_suffix("\n</completed_phase_checkpoint>")?;
        serde_json::from_str(body).ok()
    })
}

/// Keep continuous coverage as intervals before bounding the directory. The
/// loss marker records actual eviction; reaching capacity is not eviction.
fn merge_recovered_selectors(ranges: &mut Vec<serde_json::Value>, incoming: &[serde_json::Value]) {
    let mut forgotten = false;
    let mut bytes = Vec::new();
    let mut other = Vec::new();
    for selector in ranges.iter().chain(incoming) {
        if selector["kind"] == "forgotten_coverage" {
            forgotten = true;
        } else if selector["kind"] == "bytes"
            && let (Some(start), Some(end)) = (selector["start"].as_u64(), selector["end"].as_u64())
            && start <= end
        {
            bytes.push((start, end));
        } else if !other.contains(selector) {
            other.push(selector.clone());
        }
    }
    bytes.sort_unstable();
    let mut merged: Vec<(u64, u64)> = Vec::new();
    for (start, end) in bytes {
        if let Some(last) = merged.last_mut().filter(|last| start <= last.1) {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    other.extend(
        merged
            .into_iter()
            .map(|(start, end)| serde_json::json!({"kind":"bytes", "start":start, "end":end})),
    );
    forgotten |= other.len() > 64;
    let limit = if forgotten { 63 } else { 64 };
    if other.len() > limit {
        other.drain(..other.len() - limit);
    }
    if forgotten {
        other.push(serde_json::json!({"kind":"forgotten_coverage"}));
    }
    *ranges = other;
}

#[derive(Default)]
struct FailureResolutionIndex<'a> {
    successes: std::cell::OnceCell<LatestSuccessIndex<'a>>,
}

#[derive(Default)]
struct LatestSuccessIndex<'a> {
    turn_rank: BTreeMap<&'a str, usize>,
    by_turn: BTreeMap<(&'a str, &'a str, &'a str), &'a ToolHistoryCandidate>,
    authorized: BTreeMap<(&'a str, &'a str), (usize, &'a ToolHistoryCandidate)>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadStatusQuery {
    pub source_sha256: Option<String>,
    pub snapshot_id: Option<String>,
    /// Internal: select by retained-representation hash (decoded for UTF-16).
    #[serde(skip)]
    pub canonical_sha256: Option<String>,
    #[serde(default)]
    pub snapshot_offset: usize,
    #[serde(default)]
    pub range_offset: usize,
    #[serde(default)]
    pub artifact_offset: usize,
}

type ReadStatusRepresentation = (String, Option<String>, Option<u64>);
type ReadStatusSnapshotIdentity = (
    Option<String>,
    Option<String>,
    String,
    u64,
    Option<String>,
    Option<ReadStatusRepresentation>,
);

fn read_status_snapshot_id(identity: &ReadStatusSnapshotIdentity) -> Option<String> {
    // Keep the original tuple encoding for default UTF-8 snapshot IDs.
    let serialized = match &identity.5 {
        Some(_) => serde_json::to_string(identity),
        None => serde_json::to_string(&(
            &identity.0, &identity.1, &identity.2, identity.3, &identity.4,
        )),
    }.ok()?;
    Some(sha256(serialized.as_bytes()))
}

#[derive(Default)]
struct ReadStatusSnapshotCoverage {
    ranges: Vec<(u64, u64)>,
    artifacts: BTreeSet<String>,
    current: bool,
    forgotten: bool,
    observed: Option<usize>,
}

type ReverseSourceObservations<'a> = BTreeMap<&'a str, Vec<&'a WorkspaceEvidenceObservation>>;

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
        let mut matches = self.operation_attempts.values().flat_map(|history| history.iter())
            .filter(|attempt| attempt.thread_id == origin_thread_id && attempt.call_id == call_id);
        let Some(attempt) = matches.next() else { return Ok(None) };
        if matches.next().is_some() {
            return Err("ambiguous operation attempt origin".into());
        }
        persistence::read_operation_attempt_original(codex_home, storage_thread_id, attempt.clone())
            .await.map(Some)
    }

    /// Structural receipt IDs are not authentication of model-supplied claims.
    /// Compare against the already-cached local receipt, including its digest,
    /// success, freshness, evidence and recovery locator. No artifact I/O.
    pub fn authenticates_receipt(&self, item: &ResponseItem) -> bool {
        let Some((call_id, text)) = textual_output_identity(item) else {
            return false;
        };
        let Some(candidate) = self.candidates.get(call_id) else {
            return false;
        };
        if response_item_output_success(item).is_some_and(|success| success != candidate.successful)
        {
            return false;
        }
        let Some(expected) = candidate.derived.receipt.as_deref() else {
            return false;
        };
        // Compare the complete JSON object on the formatting-only fallback:
        // typed deserialization would silently discard injected unknown fields.
        text == expected
            || serde_json::from_str::<serde_json::Value>(text)
                .ok()
                .zip(serde_json::from_str::<serde_json::Value>(expected).ok())
                .is_some_and(|(actual, expected)| actual == expected)
    }

    /// Derive obtained byte coverage from existing output records. This does
    /// not read source, refresh evidence, or assert model/semantic inspection.
    pub fn read_status_page(
        &self,
        paths: &[PathBuf],
        environment_id: Option<&str>,
        items: &[ResponseItem],
        query: &ReadStatusQuery,
    ) -> serde_json::Value {
        let requested = paths
            .iter()
            .map(|path| SourceDependencyV1::new(path, false).path)
            .collect::<BTreeSet<_>>();
        let order = self
            .observation_order
            .iter()
            .enumerate()
            .map(|(index, call)| (call.as_str(), index))
            .collect::<BTreeMap<_, _>>();
        let mut outputs = BTreeMap::new();
        for candidate in self
            .candidates
            .values()
            .filter(|candidate| candidate.tool_identity == "read_file")
        {
            outputs.insert(
                candidate.call_id.clone(),
                (
                    Cow::Borrowed(candidate.bounded_model_output.as_str()),
                    candidate.source_dependencies_current,
                    &candidate.source_dependencies,
                ),
            );
        }
        for item in items {
            if let Some((call, body)) = textual_output_body(item)
                && let Some(observation) = self.workspace_evidence.get(call)
                && observation.successful
                && let Some(output) = canonical_model_visible_output_text(body)
            {
                outputs.insert(
                    call.to_string(),
                    (
                        output,
                        observation.source_dependencies_current,
                        &observation.source_dependencies,
                    ),
                );
            }
        }
        for nested in self
            .code_mode_nested_evidence
            .values()
            .flat_map(|calls| calls.iter())
        {
            if nested.1.observation.successful {
                outputs.insert(
                    nested.0.clone(),
                    (
                        Cow::Borrowed(nested.1.output.as_str()),
                        nested.1.observation.source_dependencies_current,
                        &nested.1.observation.source_dependencies,
                    ),
                );
            }
        }
        // Resolve representation precedence before filtering; otherwise an
        // older candidate could survive a newer, out-of-scope observation.
        // Unknown/legacy scopes still decode, and directories remain recursive.
        // Parse each winning representation only long enough to accumulate
        // its coverage facts for a requested path; do not retain parsed bodies.
        let mut snapshots_by_path = requested
            .iter()
            .map(|path| (source_locator_key(path), BTreeMap::new()))
            .collect::<BTreeMap<_, BTreeMap<ReadStatusSnapshotIdentity, ReadStatusSnapshotCoverage>>>();
        let mut snapshot_id_matches = BTreeMap::new();
        for (call, (output, current, _)) in outputs.into_iter().filter(|(_, (_, _, dependencies))| {
            dependencies.is_empty()
                || dependencies.iter().any(|dependency| {
                    requested
                        .iter()
                        .any(|path| source_dependency_overlaps(dependency, path))
                })
        }) {
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&output) else {
                continue;
            };
            let Some(source) = value["path"].as_str() else {
                continue;
            };
            let source = SourceDependencyV1::new(Path::new(source), false).path;
            let Some(snapshots) = snapshots_by_path.get_mut(source_locator_key(&source).as_ref())
            else {
                continue;
            };
            let environment = value["environment_id"].as_str();
            let uri = value["canonical_uri"].as_str();
            if environment_id.is_some() && environment.is_some() && environment_id != environment {
                continue;
            }
            let (Some(hash), Some(size)) = (
                value["source_sha256"].as_str(),
                value["canonical_bytes"].as_u64(),
            ) else {
                continue;
            };
            // Recovery ranges belong to the retained representation, not
            // the original UTF-16 byte hash. Keep re-encodings distinct.
            let canonical_hash = value["canonical_sha256"].as_str().unwrap_or(hash);
            if query.source_sha256.as_deref().is_some_and(|selected| selected != hash)
                || query.canonical_sha256.as_deref().is_some_and(|selected| selected != canonical_hash)
            {
                continue;
            }
            // UTF-8 is the default representation; older records spell it out.
            let encoding = value["source_encoding"].as_str().filter(|encoding| *encoding != "utf-8");
            // Only a non-default representation joins the identity, so
            // UTF-8 snapshot IDs from earlier builds and sessions still match.
            let representation = (canonical_hash != hash || encoding.is_some()).then(|| {
                (canonical_hash.to_string(), encoding.map(str::to_string), value["source_bytes"].as_u64())
            });
            // Legacy records have unknown attribution. Keep each separate;
            // matching bytes/path do not establish a shared source environment.
            let legacy = (environment.is_none() || uri.is_none()).then(|| call.clone());
            let identity = (
                environment.map(str::to_string),
                uri.map(str::to_string),
                hash.to_string(),
                size,
                legacy,
                representation,
            );
            if let Some(selected) = query.snapshot_id.as_deref() {
                let matches = if let Some(matches) = snapshot_id_matches.get(&identity) {
                    *matches
                } else {
                    let matches = read_status_snapshot_id(&identity).as_deref() == Some(selected);
                    snapshot_id_matches.insert(identity.clone(), matches);
                    matches
                };
                if !matches {
                    continue;
                }
            }
            let snapshot = snapshots.entry(identity).or_default();
            snapshot.current |= current;
            snapshot.observed = snapshot.observed.max(order.get(call.as_str()).copied());
            snapshot.forgotten |= value["coverage_history_complete"] == false;
            snapshot.forgotten |= self.recovered_ranges.contains_key(&call);
            let recovered = value["artifact_id"].as_str()
                .filter(|id| self.artifact_identity(id) == Some((size, canonical_hash)))
                .and_then(|id| self.recovered_artifacts.get(id))
                .filter(|coverage| coverage.bytes == size && coverage.sha256 == canonical_hash);
            snapshot.forgotten |= recovered.is_some_and(|coverage| {
                coverage
                    .legacy_selectors_saturated
                    .unwrap_or(coverage.selectors.len() >= 64)
            });
            collect_obtained_read_ranges(&value, size, &mut snapshot.ranges);
            if let Some(artifact) = value["artifact_id"].as_str() {
                snapshot.artifacts.insert(artifact.to_string());
            }
            // Recovery selectors are retained only after successful exact
            // delivery. Byte selectors compose without reopening snapshots;
            // other selectors remain unknown rather than inferred as bytes.
            for selector in recovered.into_iter().flat_map(|coverage| &coverage.selectors) {
                snapshot.forgotten |= selector["kind"] == "forgotten_coverage";
                if selector["kind"] == "bytes"
                    && let (Some(start), Some(end)) =
                        (selector["start"].as_u64(), selector["end"].as_u64())
                    && start <= end
                    && end <= size
                {
                    snapshot.ranges.push((start, end));
                }
            }
        }
        let rows = paths.iter().map(|path| {
            let key = SourceDependencyV1::new(path, false).path;
            let path_snapshots = snapshots_by_path.get_mut(source_locator_key(&key).as_ref());
            let mut snapshots = path_snapshots.into_iter().flatten().collect::<Vec<_>>();
            snapshots.sort_by(|left, right| right.1.observed.cmp(&left.1.observed).then_with(|| left.0.cmp(right.0)));
            let total = snapshots.len();
            let snapshots = snapshots.into_iter().skip(query.snapshot_offset).take(8).filter_map(|(identity, coverage)| {
                let id = match &query.snapshot_id {
                    Some(selected) => selected.clone(),
                    None => read_status_snapshot_id(identity)?,
                };
                let (environment, uri, hash, size, legacy, representation) = identity;
                let ReadStatusSnapshotCoverage { ranges, artifacts, current, forgotten, observed } = coverage;
                let (size, current, forgotten) = (*size, *current, *forgotten);
                ranges.sort_unstable();
                let mut merged: Vec<(u64, u64)> = Vec::new();
                for &(start, end) in ranges.iter() {
                    if let Some(last) = merged.last_mut().filter(|last| start <= last.1) {
                        last.1 = last.1.max(end);
                    } else { merged.push((start, end)); }
                }
                let covered = merged.iter().map(|(start, end)| end - start).sum::<u64>();
                let mut missing = Vec::new();
                let mut end = 0;
                for &(start, next) in &merged {
                    if start > end { missing.push((end, start)); }
                    end = next;
                }
                if end < size { missing.push((end, size)); }
                let mut snapshot = serde_json::json!({"snapshot_id":id, "source_sha256":hash, "canonical_bytes":size,
                    "environment_id":environment, "canonical_uri":uri,
                    "source_attribution":if legacy.is_some() {"unknown"} else {"recorded"},
                    "observation_recency":if observed.is_some() {"recorded"} else {"unknown"},
                    "coverage": if covered == size {"full"} else {"partial"},
                    "obtained_bytes":covered, "obtained_ranges":merged.iter().skip(query.range_offset).take(64).collect::<Vec<_>>(),
                    "omitted_obtained_ranges":merged.len().saturating_sub(query.range_offset.saturating_add(64)),
                    "next_range_offset": (merged.len().max(missing.len()) > query.range_offset.saturating_add(64)).then(|| query.range_offset.saturating_add(64)),
                    "coverage_history_complete": !forgotten,
                    "unknown_ranges": if forgotten { missing.iter().skip(query.range_offset).take(64).collect::<Vec<_>>() } else { Vec::new() },
                    "unread_ranges": if forgotten { Vec::new() } else { missing.iter().skip(query.range_offset).take(64).collect::<Vec<_>>() },
                    "omitted_unknown_ranges":if forgotten { missing.len().saturating_sub(query.range_offset.saturating_add(64)) } else { 0 },
                    "omitted_unread_ranges":if forgotten { 0 } else { missing.len().saturating_sub(query.range_offset.saturating_add(64)) },
                    "artifact_ids":artifacts.iter().skip(query.artifact_offset).take(8).collect::<Vec<_>>(),
                    "omitted_artifact_ids":artifacts.len().saturating_sub(query.artifact_offset.saturating_add(8)),
                    "next_artifact_offset":(artifacts.len() > query.artifact_offset.saturating_add(8)).then(|| query.artifact_offset.saturating_add(8)),
                    "freshness":if current {"unverified"} else {"invalidated"}});
                // Like read_file, UTF-8 snapshots omit identities and labels
                // that only a decoded snapshot distinguishes.
                if let Some((canonical_hash, source_encoding, source_bytes)) = representation {
                    if canonical_hash != hash {
                        snapshot["canonical_sha256"] = serde_json::json!(canonical_hash);
                    }
                    if let Some(encoding) = source_encoding {
                        snapshot["source_encoding"] = serde_json::json!(encoding);
                        snapshot["source_bytes"] = serde_json::json!(source_bytes);
                        snapshot["selector_coordinate_space"] = serde_json::json!("decoded_utf8");
                    }
                }
                Some(snapshot)
            }).collect::<Vec<_>>();
            serde_json::json!({"path":path, "status":if total == 0 {"unknown"} else {"observed"},
                "snapshots":snapshots, "omitted_snapshots":total.saturating_sub(query.snapshot_offset.saturating_add(8)),
                "next_snapshot_offset":(total > query.snapshot_offset.saturating_add(8)).then(|| query.snapshot_offset.saturating_add(8))})
        }).collect::<Vec<_>>();
        serde_json::json!({"paths":rows, "scope":"obtained snapshot bytes, not model-visible or semantic read coverage; missing history is unknown; no freshness check performed"})
    }

    /// A later, consumed success for exactly the same invocation resolves a
    /// failed observation. Never infer resolution from similar output or a
    /// checklist status, and revoke it when the replacement evidence is stale.
    fn failure_resolution<'a>(
        &'a self,
        candidate: &ToolHistoryCandidate,
        index: &FailureResolutionIndex<'a>,
    ) -> Option<&'a ToolHistoryCandidate> {
        let identity = candidate.supersession_identity.as_deref()?;
        if candidate.successful || !action_bound_supersession_identity(identity) {
            return None;
        }
        let action = identity.rsplit_once(':')?.0;
        let consumed = candidate.consumed_by_generation.as_ref()?;
        let index = index.successes.get_or_init(|| {
            let mut index = LatestSuccessIndex::default();
            for (rank, turn) in self.consumption_turns.iter().enumerate() {
                index.turn_rank.entry(turn.as_str()).or_insert(rank);
            }
            for replacement in self.candidates.values() {
                if !replacement.successful || !replacement.complete || !replacement.projection_eligible
                    || self.artifact_pin_source_invalidated(replacement)
                {
                    continue;
                }
                let Some(later) = replacement.consumed_by_generation.as_ref() else { continue; };
                let Some(identity) = replacement.supersession_identity.as_deref()
                    .filter(|identity| action_bound_supersession_identity(identity)) else { continue; };
                let Some((action, _)) = identity.rsplit_once(':') else { continue; };
                let tool = replacement.tool_identity.as_str();
                index.by_turn.entry((tool, action, later.turn_id.as_str())).and_modify(|best| {
                    if best.consumed_by_generation.as_ref().is_some_and(|old| old.ordinal < later.ordinal) {
                        *best = replacement;
                    }
                }).or_insert(replacement);
                if identity.starts_with("authorized-v1:")
                    && let Some(&rank) = index.turn_rank.get(later.turn_id.as_str())
                {
                    index.authorized.entry((tool, action)).and_modify(|best| {
                        if best.0 < rank {
                            *best = (rank, replacement);
                        }
                    }).or_insert((rank, replacement));
                }
            }
            index
        });
        let tool = candidate.tool_identity.as_str();
        if let Some(&later) = index.by_turn.get(&(tool, action, consumed.turn_id.as_str()))
            && later.consumed_by_generation.as_ref().is_some_and(|later| later.ordinal > consumed.ordinal)
        {
            return Some(later);
        }
        if identity.starts_with("authorized-v1:")
            && let Some(&rank) = index.turn_rank.get(consumed.turn_id.as_str())
            && let Some(&(later_rank, replacement)) = index.authorized.get(&(tool, action))
            && later_rank > rank
        {
            return Some(replacement);
        }
        None
    }

    pub fn has_phase_checkpoint(items: &[ResponseItem]) -> bool {
        items
            .iter()
            .any(|item| phase_checkpoint_ids(item).is_some())
    }

    /// Context-pressure retirement, run before an LLM compaction: consumed,
    /// successful-or-resolved outputs whose exact text is still inline and
    /// whose exact recovery rewrite saves tokens, oldest first. Outputs first consumed by
    /// the newest `keep_generations` generations stay inline as the active
    /// working set. Stops once `target_tokens` estimated tokens are saved and
    /// returns the selected call IDs with the estimated saving.
    pub fn pressure_retirement_selection(
        &self,
        items: &[ResponseItem],
        keep_generations: usize,
        target_tokens: u64,
    ) -> (Vec<String>, u64) {
        let (calls, saved, _) = self.pressure_retirement_decision(items, keep_generations, target_tokens, false);
        (calls, saved)
    }

    /// Policy and preservation evidence from the same selector, not a second
    /// eligibility implementation. Diagnostic receipts are excluded from the
    /// sampling projection, not assertions that a consumer is finished.
    pub fn pressure_retirement_decision(
        &self,
        items: &[ResponseItem],
        keep_generations: usize,
        target_tokens: u64,
        capture: bool,
    ) -> (Vec<String>, u64, serde_json::Value) {
        self.pressure_retirement_decision_excluding(
            items, keep_generations, target_tokens, capture, None, usize::MAX,
        )
    }

    /// Compute diagnostic alternatives against an immutable item sequence.
    /// Hash each inspected body at most once across the alternatives; the
    /// selector, choice and per-alternative wire evidence remain unchanged.
    pub fn capture_pressure_retirement_alternatives(
        &self,
        items: &[ResponseItem],
        kept_generations: impl IntoIterator<Item = usize>,
    ) -> serde_json::Map<String, serde_json::Value> {
        let mut hashes = RetirementCaptureHashes::default();
        kept_generations.into_iter().map(|keep| {
            let (_, _, decision) = self.pressure_retirement_decision_with_hashes(
                items, keep, u64::MAX, true, None, usize::MAX, Some(&mut hashes),
            );
            (keep.to_string(), decision)
        }).collect()
    }

    /// Charge a rewrite only when the completed logical prompt actually
    /// included the exact output and any call text that would be replaced.
    pub fn pressure_retirement_rent<'a>(
        &self,
        selected_calls: &[String],
        original: &[ResponseItem],
        delivered: &'a [ResponseItem],
    ) -> BTreeMap<&'a str, u64> {
        let selected: BTreeSet<&str> = selected_calls.iter().map(String::as_str).collect();
        let original_pairs = crate::tool_occurrence::pairs(original);
        let delivered_pairs = crate::tool_occurrence::pairs(delivered);
        let reused = crate::tool_occurrence::reused_call_ids(delivered);
        let original_positions = original.iter().enumerate().filter_map(|(index, item)| {
            let (_, is_call, id) = crate::tool_occurrence::identity(item)?;
            (!is_call && selected.contains(id)).then_some((id, index))
        }).collect::<BTreeMap<_, _>>();
        delivered.iter().enumerate().filter_map(|(index, item)| {
            let (id, output) = canonical_textual_output_identity(item)?;
            let &original_index = original_positions.get(id)?;
            let candidate = self.candidates.get(id)?;
            if has_non_text_output(item) || reused.contains(id)
                || sha256(output.as_bytes()) != candidate.derived.bounded_model_output_sha256
            {
                return None;
            }
            let rewrite = self.checkpoint_rewrite(candidate, original_pairs[original_index].map(|call| (call, &original[call])))?;
            if let Some(argument) = rewrite.argument {
                let actual = &delivered[delivered_pairs[index]?];
                let matches = match (&original[argument.index], actual) {
                    (ResponseItem::FunctionCall { arguments, .. }, ResponseItem::FunctionCall { arguments: actual, .. })
                    | (ResponseItem::CustomToolCall { input: arguments, .. }, ResponseItem::CustomToolCall { input: actual, .. }) => arguments == actual,
                    _ => false,
                };
                if !matches {
                    return None;
                }
            }
            Some((id, rewrite.saved_tokens_estimate))
        }).collect()
    }

    /// Evaluate one bounded later cut with the same eligibility checks.
    pub(crate) fn pressure_retirement_decision_excluding(
        &self,
        items: &[ResponseItem],
        keep_generations: usize,
        target_tokens: u64,
        capture: bool,
        exclude: Option<&str>,
        max_calls: usize,
    ) -> (Vec<String>, u64, serde_json::Value) {
        self.pressure_retirement_decision_with_hashes(
            items, keep_generations, target_tokens, capture, exclude, max_calls, None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn pressure_retirement_decision_with_hashes(
        &self,
        items: &[ResponseItem],
        keep_generations: usize,
        target_tokens: u64,
        capture: bool,
        exclude: Option<&str>,
        max_calls: usize,
        mut hashes: Option<&mut RetirementCaptureHashes>,
    ) -> (Vec<String>, u64, serde_json::Value) {
        let reused = crate::tool_occurrence::reused_call_ids(items);
        let retired = items
            .iter()
            .filter_map(phase_checkpoint_ids)
            .flatten()
            .collect::<BTreeSet<_>>();
        let mut kept = Vec::<&ModelGenerationId>::with_capacity(keep_generations);
        for (call_id, _) in items
            .iter()
            .rev()
            .filter_map(canonical_textual_output_identity)
        {
            if kept.len() >= keep_generations {
                break;
            }
            if let Some(generation) = self
                .candidates
                .get(call_id)
                .and_then(|candidate| candidate.consumed_by_generation.as_ref())
                && !kept.contains(&generation)
            {
                kept.push(generation);
            }
        }
        let resolutions = FailureResolutionIndex::default();
        let pairs = crate::tool_occurrence::pairs(items);
        let bounded = max_calls != usize::MAX;
        let mut selected = Vec::new();
        let mut saved = 0u64;
        let mut observed = 0usize;
        let mut rows = Vec::new();
        for (index, item) in items.iter().enumerate() {
            if saved >= target_tokens && !capture {
                break;
            }
            let Some((call_id, output)) = canonical_textual_output_identity(item) else {
                continue;
            };
            let candidate = self.candidates.get(call_id);
            let mut rewrite = None;
            let mut resolution_call_id = None;
            let reason = if saved >= target_tokens { "target_satisfied" }
                else if let Some(candidate) = candidate {
                    if reused.contains(call_id) { "reused_call_id" }
                    else if retired.contains(call_id) { "already_retired" }
                    else if has_non_text_output(item) { "non_text_output" }
                    else if candidate.consumed_by_generation.is_none() { "not_consumed" }
                    else if candidate.consumed_by_generation.as_ref().is_some_and(|generation| kept.contains(&generation)) { "active_generation" }
                    else if !candidate.successful && {
                        resolution_call_id = self.failure_resolution(candidate, &resolutions).map(|resolved| resolved.call_id.as_str());
                        resolution_call_id.is_none()
                    } { "unresolved_failure" }
                    else if {
                        let expected = &candidate.derived.bounded_model_output_sha256;
                        match &mut hashes {
                            Some(hashes) => hashes.output_text.entry(index)
                                .or_insert_with(|| sha256(output.as_bytes())).as_str() != expected,
                            None => sha256(output.as_bytes()) != *expected,
                        }
                    } { "representation_changed" }
                    else if exclude == Some(call_id) { "before_candidate_cut" }
                    else if let Some(replacement) = self.checkpoint_rewrite(candidate, pairs[index].map(|call| (call, &items[call]))) {
                        let reclaim = replacement.saved_tokens_estimate;
                        rewrite = Some(replacement);
                        if selected.len() >= max_calls {
                            "selection_limit"
                        } else if selected.len() == max_calls - 1 && reclaim < target_tokens - saved {
                            "insufficient_reclaim_for_last_slot"
                        } else {
                            saved = saved.saturating_add(reclaim);
                            selected.push(call_id.to_owned());
                            "selected"
                        }
                    } else { "no_smaller_recovery_pin" }
                } else { "untracked_output" };
            if (capture && (observed < 1024 || reason == "selected"))
                || (bounded && rewrite.is_some())
            {
                rows.push((item, call_id, output.len(), candidate, rewrite, resolution_call_id, reason, index));
            }
            observed += 1;
        }
        // Keep the original oldest-first choice when it works. If a weak old
        // output made the bounded alternative infeasible, the largest savings
        // under the same limit determine whether any valid cut can meet it.
        if bounded && saved < target_tokens && max_calls > 0 {
            let mut ranked = rows.iter().enumerate().filter_map(|(index, row)| {
                row.4.as_ref().map(|rewrite| (std::cmp::Reverse(rewrite.saved_tokens_estimate), index))
            }).collect::<Vec<_>>();
            ranked.sort_unstable();
            let mut alternative_saved = 0u64;
            let mut alternative_rows = BTreeSet::new();
            for (std::cmp::Reverse(reclaim), index) in ranked.into_iter().take(max_calls) {
                alternative_saved = alternative_saved.saturating_add(reclaim);
                alternative_rows.insert(index);
                if alternative_saved >= target_tokens {
                    break;
                }
            }
            if alternative_saved >= target_tokens {
                saved = alternative_saved;
                selected.clear();
                for (index, row) in rows.iter_mut().enumerate() {
                    if alternative_rows.contains(&index) {
                        row.6 = "selected";
                        selected.push(row.1.to_owned());
                    } else if row.6 == "selected" {
                        row.6 = "selection_limit";
                    }
                }
            }
        }
        let decisions = if capture {
            let mut decisions = Vec::new();
            for (item, call_id, output_bytes, candidate, rewrite, resolution_call_id, reason, index) in rows {
                if decisions.len() >= 1024 && reason != "selected" {
                    continue;
                }
                let output_item_sha256 = match &mut hashes {
                    Some(hashes) => hashes.output_item.entry(index)
                        .or_insert_with(|| retirement_item_sha256(item)).clone(),
                    None => retirement_item_sha256(item),
                };
                decisions.push(serde_json::json!({
                    "call_id":call_id, "reason":reason,
                    "artifact_id":candidate.map(|candidate| &candidate.artifact_id),
                    "output_sha256":candidate.map(|candidate| &candidate.derived.bounded_model_output_sha256),
                    "output_item_sha256":output_item_sha256,
                    "model_bytes":output_bytes,
                    "model_tokens_estimate":candidate.map(|candidate| candidate.derived.bounded_model_output_tokens),
                    "pin_tokens_estimate":rewrite.as_ref().map(|rewrite| rewrite.pin.estimated_tokens),
                    "replacement":rewrite.as_ref().map(CheckpointRewrite::evidence),
                    "eligibility_state":candidate.map(|candidate| serde_json::json!({
                        "complete":candidate.complete,
                        "projection_eligible":candidate.projection_eligible,
                        "successful":candidate.successful,
                        "consumed_by_generation":candidate.consumed_by_generation,
                        "in_kept_generations":candidate.consumed_by_generation.as_ref()
                            .is_some_and(|generation| kept.contains(&generation)),
                        "source_dependencies_current":candidate.source_dependencies_current,
                        "source_dependencies":candidate.source_dependencies,
                    })),
                    "lifecycle":candidate.zip(rewrite.as_ref()).filter(|_| reason == "selected").map(|(candidate, rewrite)| serde_json::json!({
                        "eligibility_rule":"consumed_exact_text_with_smaller_complete_recovery_pair_v2",
                        "consumed_by_generation":candidate.consumed_by_generation,
                        "successful":candidate.successful,
                        "resolution_call_id":resolution_call_id,
                        "complete":candidate.complete,
                        "projection_eligible":candidate.projection_eligible,
                        "kept_generations":keep_generations,
                        "minimum_raw_tokens":MINIMUM_RAW_TOKENS,
                        "minimum_saved_tokens":MINIMUM_SAVED_TOKENS,
                        "minimum_relative_savings_percent":MINIMUM_RELATIVE_SAVINGS_PERCENT,
                        "artifact_sha256":candidate.artifact_sha256,
                        "artifact_bytes":candidate.artifact_bytes,
                        "preserved":candidate.checkpoint_preservation(rewrite.pin),
                        "semantic_necessity":"unknown; not an eligibility input",
                    })),
                }));
            }
            decisions
        } else {
            Vec::new()
        };
        (selected, saved, serde_json::json!({"schema_version":1,
            "rule":"consumed_successful_or_resolved_exact_text_smaller_pair_oldest_first_v2",
            "keep_generations":keep_generations, "kept_generations":kept,
            "target_tokens_estimate":target_tokens,
            "minimum_raw_tokens":MINIMUM_RAW_TOKENS,
            "minimum_saved_tokens":MINIMUM_SAVED_TOKENS,
            "minimum_relative_savings_percent":MINIMUM_RELATIVE_SAVINGS_PERCENT,
            "complete":observed == decisions.len(), "actual_count":observed, "rows":decisions}))
    }

    fn is_persisted_empty(&self) -> bool {
        self.operation_attempts.is_empty()
            && self.candidates.is_empty()
            && self.untracked_consumption.is_empty()
            && self.internal_artifact_origins.is_empty()
            && self.workspace_evidence.is_empty()
            && self.non_workspace_code_mode_calls.is_empty()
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

    pub fn invalidate_source_dependencies_excluding_call_ids(
        &mut self,
        affected_paths: Option<&BTreeSet<PathBuf>>,
        current_workspace_identity: Option<&WorkspaceEvidenceIdentity>,
        excluded_call_ids: &BTreeSet<String>,
    ) -> bool {
        let normalized_affected = affected_paths.map(|paths| {
            paths
                .iter()
                .map(|path| source_path_key(path))
                .collect::<BTreeSet<_>>()
        });
        let mut changed = false;
        for (call_id, candidate) in &mut self.candidates {
            if excluded_call_ids.contains(call_id) {
                continue;
            }
            if !candidate.source_dependencies_current {
                continue;
            }
            let affected = if candidate.source_dependencies.is_empty() {
                tool_observes_workspace(&candidate.tool_identity)
            } else {
                normalized_affected.as_ref().is_none_or(|paths| {
                    candidate
                        .source_dependencies
                        .iter()
                        .any(|dependency| affected_paths_overlap_dependency(paths, dependency))
                })
            };
            if affected {
                candidate.source_dependencies_current = false;
                candidate.refresh_receipt_after_source_invalidation();
                changed = true;
            }
        }
        let mut stale_calls = BTreeSet::new();
        for observation in self.workspace_evidence.values_mut().chain(
            self.code_mode_nested_evidence
                .values_mut()
                .flat_map(|results| results.values_mut().map(|result| &mut result.observation)),
        ) {
            if excluded_call_ids.contains(&observation.call_id) {
                continue;
            }
            if !observation.source_dependencies_current {
                stale_calls.insert(observation.call_id.clone());
                continue;
            }
            let affected = !observation.has_complete_source_scope()
                || observation.source_dependencies.is_empty()
                || normalized_affected.as_ref().is_none_or(|paths| {
                    observation
                        .source_dependencies
                        .iter()
                        .any(|dependency| affected_paths_overlap_dependency(paths, dependency))
                });
            if affected {
                observation.source_dependencies_current = false;
                stale_calls.insert(observation.call_id.clone());
                changed = true;
            } else if observation.revision.as_ref() != current_workspace_identity {
                // An exact, disjoint mutation is the proof that permits this
                // dependency-scoped result to advance to the new repository
                // identity. Unobserved external identity changes still fail closed.
                observation.revision = current_workspace_identity.cloned();
                changed = true;
            }
        }
        for (parent, children) in &self.code_mode_nested_evidence {
            if !excluded_call_ids.contains(parent)
                && children.keys().any(|child| stale_calls.contains(child))
            {
                if let Some(observation) = self.workspace_evidence.get_mut(parent) {
                    changed |= std::mem::replace(&mut observation.source_dependencies_current, false);
                }
            }
        }
        for (call_id, observation) in &self.workspace_evidence {
            if !observation.source_dependencies_current && !excluded_call_ids.contains(call_id) {
                stale_calls.insert(call_id.clone());
            }
        }
        for call_id in stale_calls {
            if let Some(candidate) = self.candidates.get_mut(&call_id)
                && std::mem::replace(&mut candidate.source_dependencies_current, false)
            {
                candidate.refresh_receipt_after_source_invalidation();
                changed = true;
            }
        }
        changed
    }

    pub fn register_workspace_evidence(&mut self, observation: WorkspaceEvidenceObservation) {
        self.register_workspace_evidence_if_changed(observation);
    }

    fn register_workspace_evidence_if_changed(
        &mut self,
        mut observation: WorkspaceEvidenceObservation,
    ) -> bool {
        if self.code_mode_nested_evidence.get(&observation.call_id).is_some_and(|children| {
            children.values().any(|child| {
                !self.workspace_evidence.get(&child.observation.call_id)
                    .unwrap_or(&child.observation).source_dependencies_current
            })
        }) {
            observation.source_dependencies_current = false;
        }
        if !self.candidates.contains_key(&observation.call_id)
            && !self.workspace_evidence.contains_key(&observation.call_id)
        {
            self.observation_order.push(observation.call_id.clone());
        }
        let call_id = observation.call_id.clone();
        let (current, mut changed) = match self.workspace_evidence.entry(call_id.clone()) {
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                // Re-registering the same acquired output is not a new read.
                let current = &mut entry.get_mut().source_dependencies_current;
                let old = *current;
                *current &= observation.source_dependencies_current;
                (*current, old != *current)
            }
            std::collections::btree_map::Entry::Vacant(entry) => {
                (entry.insert(observation).source_dependencies_current, true)
            }
        };
        if !current
            && let Some(candidate) = self.candidates.get_mut(&call_id)
            && std::mem::replace(&mut candidate.source_dependencies_current, false)
        {
            candidate.refresh_receipt_after_source_invalidation();
            changed = true;
        }
        changed
    }

    pub fn register_non_workspace_code_mode_call(&mut self, call_id: String) {
        self.register_non_workspace_code_mode_call_if_changed(call_id);
    }

    fn register_non_workspace_code_mode_call_if_changed(&mut self, call_id: String) -> bool {
        let removed = self.workspace_evidence.remove(&call_id).is_some();
        self.non_workspace_code_mode_calls.insert(call_id) || removed
    }

    /// Records exposure-ledger entries that were created or lowered in rank by
    /// a sent request. A later, less complete exposure never hides that the
    /// model already saw a more complete form.
    fn record_exposed_representations(
        &mut self,
        exposed_representations: &BTreeMap<String, ExposedRepresentation>,
    ) -> bool {
        let mut changed = false;
        for (call_id, representation) in exposed_representations {
            match self.exposed_representations.get(call_id) {
                Some(existing) if existing.rank() <= representation.rank() => {}
                _ => {
                    self.exposed_representations
                        .insert(call_id.clone(), representation.clone());
                    changed = true;
                }
            }
        }
        changed
    }

    /// Identify first-time checkpoint replacements from the provider-bound
    /// input, not from a projection that was merely prepared.
    pub(crate) fn delivered_retired_failure_pins(
        &self,
        delivered: &[ResponseItem],
        provider_history: &[ResponseItem],
        canonical: &[ResponseItem],
    ) -> BTreeMap<String, RetiredFailurePin> {
        let mut bindings = None;
        let mut result = BTreeMap::new();
        for (call_id, output) in delivered.iter().filter_map(canonical_textual_output_identity) {
            let Some(candidate) = self.candidates.get(call_id) else { continue };
            if candidate.successful
                || self.retired_failure_pins.get(call_id).is_some_and(|pin| pin.matches(candidate))
                || !output.starts_with('{')
                || output == candidate.bounded_model_output.as_str()
            {
                continue;
            }
            let Some(pins) = self.checkpoint_pins(candidate) else { continue };
            if output != pins.base.text.as_str()
                && !pins.enriched.as_ref().is_some_and(|pin| output == pin.text.as_str())
            {
                continue;
            }
            let (retired, reused, raw_pairs, provider_pairs) = bindings.get_or_insert_with(|| {
                (
                    canonical.iter().filter_map(phase_checkpoint_ids).flatten().collect::<BTreeSet<_>>(),
                    crate::tool_occurrence::reused_call_ids(canonical),
                    crate::tool_occurrence::pairs(canonical),
                    crate::tool_occurrence::pairs(provider_history),
                )
            });
            if !retired.contains(call_id) || reused.contains(call_id) {
                continue;
            }
            let raw_index = canonical.iter().position(|item| {
                output_call_id(item) == Some(call_id) && !has_non_text_output(item)
                    && canonical_textual_output_identity(item).is_some_and(|(_, raw)| {
                        sha256(raw.as_bytes()) == candidate.derived.bounded_model_output_sha256
                    })
            });
            let provider_index = provider_history.iter().position(|item| {
                canonical_textual_output_identity(item).is_some_and(|(id, text)| {
                    id == call_id && text == output && !has_non_text_output(item)
                })
            });
            let (Some(raw_index), Some(provider_index)) = (raw_index, provider_index) else { continue };
            let argument_stub = raw_pairs[raw_index]
                .zip(provider_pairs[provider_index])
                .and_then(|(raw, sent)| {
                    let argument = checkpoint_argument(raw, &canonical[raw])?;
                    tool_argument_text(&provider_history[sent])
                        .filter(|text| *text == argument.stub.as_str())?;
                    Some(argument.stub)
                });
            result.insert(call_id.to_owned(), RetiredFailurePin {
                raw_sha256: candidate.derived.bounded_model_output_sha256.clone(),
                artifact_id: candidate.artifact_id.clone(),
                artifact_sha256: candidate.artifact_sha256.clone(),
                artifact_bytes: candidate.artifact_bytes,
                output: output.into_owned(),
                argument_stub,
            });
        }
        result
    }

    pub(crate) fn record_retired_failure_pins(
        &mut self,
        pins: &BTreeMap<String, RetiredFailurePin>,
    ) -> bool {
        let mut changed = false;
        for (call, pin) in pins {
            if self.candidates.get(call).is_some_and(|candidate| pin.matches(candidate))
                && !self.retired_failure_pins.get(call).is_some_and(|saved| {
                    self.candidates.get(call).is_some_and(|candidate| saved.matches(candidate))
                })
            {
                self.retired_failure_pins.insert(call.clone(), pin.clone());
                changed = true;
            }
        }
        changed
    }

    pub fn mark_consumed_with_delta(
        &mut self,
        input: &[ResponseItem],
        generation: ModelGenerationId,
    ) -> BTreeSet<String> {
        if !self.consumption_turns.contains(&generation.turn_id) {
            self.consumption_turns.push(generation.turn_id.clone());
        }
        let reused = crate::tool_occurrence::reused_call_ids(input);
        let exposed = input
            .iter()
            .filter_map(|item| {
                let (call_id, body) = textual_output_body(item)?;
                if reused.contains(call_id) {
                    return None;
                }
                let candidate = self.candidates.get(call_id);
                if match candidate {
                    Some(candidate) => candidate.consumed_by_generation.is_some(),
                    None => self.untracked_consumption.contains_key(call_id),
                } {
                    return None;
                }
                let output_sha256 = if candidate.is_some() {
                    Some(sha256(canonical_model_visible_output_text(body)?.as_bytes()))
                } else {
                    // With no candidate, only textual presence matters.
                    if let FunctionCallOutputBody::ContentItems(items) = body
                        && !items.iter().any(|item| {
                            matches!(item, FunctionCallOutputContentItem::InputText { .. })
                        })
                    {
                        return None;
                    }
                    None
                };
                Some((call_id, output_sha256))
            })
            .collect::<BTreeMap<_, _>>();
        let mut changed_call_ids = BTreeSet::new();
        for (call_id, output_sha256) in exposed {
            match self.candidates.get_mut(call_id) {
                Some(candidate)
                    if output_sha256.as_ref()
                        == Some(&candidate.derived.bounded_model_output_sha256) =>
                {
                    candidate.consumed_by_generation = Some(generation.clone());
                }
                Some(_) => continue,
                None => {
                    self.untracked_consumption
                        .insert(call_id.to_string(), generation.clone());
                }
            }
            changed_call_ids.insert(call_id.to_string());
        }
        changed_call_ids
    }

    fn mark_call_ids_consumed(
        &mut self,
        call_ids: &BTreeSet<String>,
        generation: &ModelGenerationId,
    ) -> bool {
        if !self.consumption_turns.contains(&generation.turn_id) {
            self.consumption_turns.push(generation.turn_id.clone());
        }
        let mut changed = false;
        for call_id in call_ids {
            if let Some(candidate) = self.candidates.get_mut(call_id) {
                if candidate.consumed_by_generation.is_none() {
                    candidate.consumed_by_generation = Some(generation.clone());
                    changed = true;
                }
            } else if let std::collections::btree_map::Entry::Vacant(entry) =
                self.untracked_consumption.entry(call_id.clone())
            {
                entry.insert(generation.clone());
                changed = true;
            }
        }
        changed
    }

    /// Returns the items unchanged. Freshness is carried by receipt and pin
    /// metadata (`source_dependencies_current`), not by appended notices, so
    /// nearby comments about freshness notices describe a retired mechanism;
    /// the workspace arguments are kept for the callers' shared signature.
    pub fn project_workspace_freshness_with_cache(
        &self,
        items: Arc<[ResponseItem]>,
        _workspace_identity: Option<&WorkspaceEvidenceIdentity>,
        _git_workspace: &impl Sync,
    ) -> ToolHistoryProjection {
        ToolHistoryProjection {
            items: Arc::clone(&items),
            unreplaced_items: items,
            substitutions: Arc::from([]),
        }
    }

    /// Sampling retains the working set across user turns. A final answer is
    /// not a checkpoint: a follow-up may make the same evidence actionable.
    /// Phase checkpoints (explicit or context-pressure) and budgeted
    /// compaction remain retirement owners.
    pub fn project_sampling_with_workspace_cache(
        &self,
        items: Arc<[ResponseItem]>,
        _workspace_identity: Option<&WorkspaceEvidenceIdentity>,
        _git_workspace: &impl Sync,
    ) -> ToolHistoryProjection {
        let checkpointed = self.apply_checkpoint_pins(&items);
        ToolHistoryProjection {
            items: Arc::clone(&checkpointed),
            unreplaced_items: checkpointed,
            ..Default::default()
        }
    }

    /// Replace outputs retired by phase checkpoints with their recovery pins.
    /// Sampling and its token estimate share this, so the estimate that drives
    /// automatic compaction sees the prompt sampling will actually send.
    pub fn apply_checkpoint_pins(&self, items: &Arc<[ResponseItem]>) -> Arc<[ResponseItem]> {
        // Explicit phase checkpoints can also retire current-task evidence.
        let mut retired = BTreeSet::new();
        let mut pressure_cleanup = false;
        for item in items.iter() {
            if let Some(payload) = phase_checkpoint_payload(item) {
                pressure_cleanup |= payload["source"] == PRESSURE_RETIREMENT_SOURCE;
                if let Some(receipts) = payload["receipts"].as_object() {
                    retired.extend(receipts.keys().cloned());
                }
            }
        }
        if retired.is_empty() {
            return if pressure_cleanup {
                items.iter().filter(|item| !phase_checkpoint_payload(item)
                    .is_some_and(|payload| payload["source"] == PRESSURE_RETIREMENT_SOURCE))
                    .cloned().collect::<Vec<_>>().into()
            } else {
                Arc::clone(items)
            };
        }
        let reused = crate::tool_occurrence::reused_call_ids(items);
        let mut checkpointed = ProjectedResponseItems::Shared(Arc::clone(items));
        let pairs = crate::tool_occurrence::pairs(items);
        let resolutions = FailureResolutionIndex::default();
        for (index, item) in items.iter().enumerate() {
            let Some((call_id, output)) = canonical_textual_output_identity(item) else {
                continue;
            };
            if reused.contains(call_id)
                || !retired.contains(call_id)
                || has_non_text_output(item)
            {
                continue;
            }
            let Some(candidate) = self.candidates.get(call_id) else {
                continue;
            };
            if candidate.consumed_by_generation.is_none()
                || sha256(output.as_bytes()) != candidate.derived.bounded_model_output_sha256
            {
                continue;
            }
            let call = pairs[index].map(|call| (call, &items[call]));
            let (pin_text, argument) = if let Some(pin) = self.retired_failure_pins.get(call_id)
                .filter(|pin| pin.matches(candidate))
            {
                let argument = pin.argument_stub.as_ref().and_then(|stub| {
                    let (index, item) = call?;
                    checkpoint_argument(index, item).filter(|argument| &argument.stub == stub)
                });
                (&pin.output, argument)
            } else {
                if !candidate.successful && self.failure_resolution(candidate, &resolutions).is_none() {
                    continue;
                }
                let Some(rewrite) = self.checkpoint_rewrite(candidate, call) else { continue };
                (&rewrite.pin.text, rewrite.argument)
            };
            let pin_text = if self.artifact_pin_source_invalidated(candidate) {
                qualify_stale_pin(pin_text).unwrap_or_else(|| pin_text.clone())
            } else {
                pin_text.clone()
            };
            let updated = checkpointed.make_owned();
            if let Some((_, body)) = textual_output_body_mut(&mut updated[index]) {
                replace_model_visible_output_text(body, pin_text);
                if let Some(argument) = argument {
                    match &mut updated[argument.index] {
                        ResponseItem::FunctionCall { arguments, .. } => *arguments = argument.stub,
                        ResponseItem::CustomToolCall { input, .. } => *input = argument.stub,
                        _ => unreachable!("checkpoint argument was derived from this call"),
                    }
                }
            }
        }
        // Recovery pins carry the needed addresses. Runtime retirement records
        // remain in canonical history, not in every subsequent model request.
        if pressure_cleanup {
            checkpointed.make_owned().retain(|item| {
                !phase_checkpoint_payload(item)
                    .is_some_and(|payload| payload["source"] == PRESSURE_RETIREMENT_SOURCE)
            });
        }
        checkpointed.into_shared()
    }



    /// Extend the projection sent in the previous sampling request by the items
    /// prepared since, instead of re-running the budget over items the model
    /// already received.
    ///
    /// Consumption marks change after every generation, so a fresh budget pass
    /// rewrote or dropped earlier outputs on nearly every continuation request.
    /// Each rewrite moved the provider's prompt-prefix cache boundary back to
    /// that item, and evicting evidence the model had just read made it re-read
    /// the same files. Earlier items, across user turns too, therefore keep
    /// exactly the representation they were sent with. Freshness invalidations
    /// are appended after new history, preserving the complete earlier request
    /// prefix. Returns `None` when the anchor no longer prefixes the prepared
    /// items or a phase checkpoint follows it, in which case the caller runs the
    /// full projection.
    pub fn project_continuation_with_workspace_cache(
        &self,
        anchor: &SamplingProjectionAnchor,
        prepared_items: Arc<[ResponseItem]>,
        _workspace_identity: Option<&WorkspaceEvidenceIdentity>,
        _git_workspace: &impl Sync,
    ) -> Option<ToolHistoryProjection> {
        let anchored_len = anchor.prepared_items.len();
        if !Arc::ptr_eq(&prepared_items, &anchor.prepared_items)
            && (prepared_items.len() < anchored_len
                || prepared_items[..anchored_len] != anchor.prepared_items[..])
        {
            return None;
        }
        let tail = &prepared_items[anchored_len..];
        // Agent messages and real user requests both continue the earlier
        // layout, so the provider's cached prefix survives a new user turn.
        // Only a phase checkpoint (or compaction) re-lays out the prompt and
        // retires evidence and accumulated freshness notices. Consolidating
        // notices at a user turn re-sent everything after the first of them
        // uncached, which cost far more than the mostly cached notices reclaimed.
        if Self::has_phase_checkpoint(tail) {
            return None;
        }
        let extend = |base: &Arc<[ResponseItem]>| -> Arc<[ResponseItem]> {
            if Arc::ptr_eq(base, &anchor.prepared_items) {
                // No earlier projection changed the prefix (including by
                // appending freshness notices). The transport-ready input is
                // already base + tail; do not deep-copy it a second time.
                Arc::clone(&prepared_items)
            } else if tail.is_empty() {
                Arc::clone(base)
            } else {
                let mut items = Vec::with_capacity(base.len().saturating_add(tail.len()));
                items.extend(base.iter().cloned());
                items.extend(tail.iter().cloned());
                items.into()
            }
        };
        let items = extend(&anchor.projection.items);
        let unreplaced_items = if Arc::ptr_eq(
            &anchor.projection.unreplaced_items,
            &anchor.projection.items,
        ) {
            Arc::clone(&items)
        } else {
            extend(&anchor.projection.unreplaced_items)
        };
        // This path only appends items and freshness notices. The anchored
        // receipts and their indices are unchanged, so retain their proven hashes.
        Some(ToolHistoryProjection {
            items,
            unreplaced_items,
            substitutions: Arc::clone(&anchor.projection.substitutions),
        })
    }

    pub fn requires_workspace_evidence_validation(&self, _items: &[ResponseItem]) -> bool {
        // Historical outputs are not assertions about the current checkout.
        false
    }

    pub fn can_use_root_only_workspace_identity(&self, items: &[ResponseItem]) -> bool {
        // is_current ignores Git digests when an observation has path watches.
        // Keep legacy, missing and partially scoped evidence on the full-capture
        // path, including nested results and recovered artifact origins.
        let requirements = self.workspace_evidence_requirements(items);
        let covered = |observation: &WorkspaceEvidenceObservation| {
            // An explicitly unavailable, unscoped observation stays unknown
            // for every current identity. Scanning cannot improve its proof;
            // retain normal projection/invalidation without requiring digests.
            if observation.source_dependencies.is_empty()
                && observation
                    .revision
                    .as_ref()
                    .is_some_and(|identity| identity.unavailable)
            {
                return true;
            }
            observation.has_complete_source_scope()
                && observation.revision.as_ref().is_some_and(|identity| {
                    !identity.unavailable && identity.repository_root.is_some()
                })
                && !observation.source_dependencies.is_empty()
                && observation.source_path_observations.len()
                    == observation.source_dependencies.len()
                && observation
                    .source_path_observations
                    .iter()
                    .map(SourcePathChangeObservation::source_dependency)
                    .collect::<BTreeSet<_>>()
                    == observation.source_dependencies
        };
        !requirements.is_empty()
            && requirements.iter().all(|(call_id, origin)| {
                self.workspace_evidence.get(origin).is_some_and(covered)
                    && self
                        .code_mode_nested_evidence
                        .get(call_id)
                        .is_none_or(|nested| {
                            nested.values().all(|result| covered(&result.observation))
                        })
            })
    }



    fn workspace_evidence_requirements(&self, items: &[ResponseItem]) -> BTreeMap<String, String> {
        // A missing observation in an older ledger does not prove that an
        // artifact was independent of workspace contents. Retained original
        // arguments can still prove the current known-writer/history cases.
        let calls = items
            .iter()
            .filter_map(|item| match item {
                ResponseItem::FunctionCall {
                    name,
                    arguments,
                    call_id,
                    ..
                }
                | ResponseItem::CustomToolCall {
                    name,
                    input: arguments,
                    call_id,
                    ..
                } => Some((
                    name,
                    arguments,
                    call_id,
                    self.workspace_evidence.contains_key(call_id)
                        || tool_call_observes_workspace_parts(name, arguments),
                )),
                _ => None,
            })
            .collect::<Vec<_>>();
        let non_workspace_command_origins = calls
            .iter()
            .filter(|(name, _, _, observes)| tool_observes_workspace(name) && !observes)
            .map(|(_, _, call_id, _)| call_id.as_str())
            .collect::<BTreeSet<_>>();
        let mut requirements = BTreeMap::<String, String>::new();
        for &(name, arguments, call_id, observes_workspace) in &calls {
            // Code-mode's `functions.exec` carrier can contain repository
            // reads even though the carrier itself is not a host executable.
            // Explicitly registered evidence is authoritative for any other
            // tool whose current classifier no longer exposes that detail.
            let code_mode_workspace_state_unknown = name == "functions.exec"
                && !self.non_workspace_code_mode_calls.contains(call_id)
                && !self.workspace_evidence.contains_key(call_id);
            let call_observes_workspace = code_mode_workspace_state_unknown || observes_workspace;
            if call_observes_workspace || self.workspace_evidence.contains_key(call_id) {
                requirements.insert(call_id.clone(), call_id.clone());
                continue;
            }
            if name != "read_tool_output" {
                continue;
            }
            let Some(artifact_id) = read_tool_output_artifact_id(arguments) else {
                continue;
            };
            let origin = self
                .artifact_call_ids
                .get(&artifact_id)
                .and_then(|call_id| self.candidates.get(call_id));
            match origin {
                Some(candidate)
                    if (candidate.tool_identity == "functions.exec"
                        && !self
                            .non_workspace_code_mode_calls
                            .contains(&candidate.call_id))
                        || self.workspace_evidence.contains_key(&candidate.call_id)
                        || (tool_observes_workspace(&candidate.tool_identity)
                            && !non_workspace_command_origins
                                .contains(candidate.call_id.as_str())) =>
                {
                    requirements.insert(call_id.clone(), candidate.call_id.clone());
                }
                Some(_) => {}
                None => {
                    // Legacy or missing provenance cannot safely establish that recovered
                    // output was independent of the workspace revision.
                    requirements.insert(
                        call_id.clone(),
                        self.artifact_call_ids
                            .get(&artifact_id)
                            .cloned()
                            .unwrap_or_else(|| call_id.clone()),
                    );
                }
            };
        }
        requirements
    }

    /// Match literal substrings, including overlapping or arbitrary legacy handles.
    /// Canonical artifact IDs have the UUID display shape, so they can all be
    /// found in one scan without a per-artifact traversal of the history.
    fn internal_artifact_references<'a>(
        &self,
        chunks: impl IntoIterator<Item = &'a str>,
    ) -> BTreeSet<String> {
        let mut chunks = chunks.into_iter();
        if self.internal_artifact_origins.is_empty() {
            return BTreeSet::new();
        }
        let Some(first) = chunks.next() else {
            return self.internal_artifact_origins.keys().filter(|id| id.is_empty()).cloned().collect();
        };
        if let Some((id, _)) = self.internal_artifact_origins.first_key_value()
            && self.internal_artifact_origins.len() == 1
            && !id.contains('\n')
        {
            return std::iter::once(first)
                .chain(chunks)
                .any(|chunk| chunk.contains(id.as_str()))
                .then(|| id.clone())
                .into_iter()
                .collect();
        }
        fn uuid_shaped(bytes: &[u8]) -> bool {
            bytes.len() == 36 && [8, 13, 18, 23].into_iter().all(|index| bytes[index] == b'-')
        }
        let legacy_ids = self
            .internal_artifact_origins
            .keys()
            .filter(|id| id.contains('\n') || !uuid_shaped(id.as_bytes()))
            .collect::<Vec<_>>();
        let mut references = BTreeSet::new();
        let mut legacy_chunks = Vec::new();
        for chunk in std::iter::once(first).chain(chunks) {
            if !legacy_ids.is_empty() {
                legacy_chunks.push(chunk);
            }
            for hyphen in memchr::memchr_iter(b'-', chunk.as_bytes()) {
                let Some(start) = hyphen.checked_sub(8) else { continue };
                let Some(candidate) = chunk.get(start..start.saturating_add(36)) else { continue };
                if uuid_shaped(candidate.as_bytes())
                    && let Some((id, _)) = self.internal_artifact_origins.get_key_value(candidate)
                {
                    references.insert(id.clone());
                }
            }
        }
        // Legacy handles can even span the newline between nested outputs. In
        // that case preserve the original joined-text matching semantics.
        if !legacy_ids.is_empty() {
            let text = match legacy_chunks.as_slice() {
                [chunk] => Cow::Borrowed(*chunk),
                chunks => Cow::Owned(chunks.join("\n")),
            };
            references.extend(legacy_ids.into_iter().filter(|id| text.contains(id.as_str())).cloned());
        }
        references
    }

    pub fn retain_for_history(&mut self, items: &[ResponseItem]) {
        let serialized = if self.internal_artifact_origins.is_empty() {
            String::new()
        } else {
            serde_json::to_string(items).unwrap_or_default()
        };
        let references = self.internal_artifact_references([serialized.as_str()]);
        // Legacy directories are hydrated on load. If exact membership could
        // not be read/authenticated, do not guess and delete their dependencies.
        if self
            .internal_artifact_origins
            .iter()
            .any(|(id, ArtifactOrigin(source, _, _, _))| {
                source == "context:artifact_directory"
                    && references.contains(id)
                    && !self.artifact_directory_members.contains_key(id)
            })
        {
            return;
        }
        // Candidate references require typed receipts or explicit reads, not
        // coincidental IDs in prose. Host context directories keep their path.
        let mut artifacts = references.clone();
        let mut pending = artifacts.iter().cloned().collect::<Vec<_>>();
        while let Some(id) = pending.pop() {
            if self.internal_artifact_origins.get(&id).is_some_and(
                |ArtifactOrigin(source, _, _, _)| source == "context:artifact_directory",
            ) && !self.artifact_directory_members.contains_key(&id)
            {
                return;
            }
            for member in self
                .artifact_directory_members
                .get(&id)
                .into_iter()
                .flatten()
            {
                if artifacts.insert(member.clone()) {
                    pending.push(member.clone());
                }
            }
        }
        let mut live = items
            .iter()
            .filter_map(output_call_id)
            .map(str::to_string)
            .collect::<BTreeSet<_>>();
        for item in items {
            let (ResponseItem::FunctionCall {
                name, arguments, ..
            }
            | ResponseItem::CustomToolCall {
                name,
                input: arguments,
                ..
            }) = item
            else {
                continue;
            };
            if name != "read_tool_output" {
                continue;
            }
            let Some(artifact_id) = read_tool_output_artifact_id(arguments) else {
                continue;
            };
            if let Some(origin_call_id) = self.artifact_call_ids.get(&artifact_id) {
                live.insert(origin_call_id.clone());
            }
        }
        live.extend(
            self.scan_artifact_references(items, false)
                .candidate_positions
                .into_keys(),
        );
        live.extend(
            artifacts
                .iter()
                .filter_map(|id| self.artifact_call_ids.get(id))
                .cloned(),
        );
        live.extend(
            self.candidates
                .values()
                .filter(|candidate| artifacts.contains(&candidate.artifact_id))
                .map(|candidate| candidate.call_id.clone()),
        );
        for (artifact_id, ArtifactOrigin(call_id, _, _, _)) in &self.internal_artifact_origins {
            if references.contains(artifact_id) {
                live.insert(call_id.clone());
            }
        }
        let nested_calls = self
            .code_mode_nested_evidence
            .iter()
            .filter(|(parent, _)| live.contains(*parent))
            .flat_map(|(_, results)| results.keys().cloned())
            .collect::<Vec<_>>();
        live.extend(nested_calls);
        // Host context sources share names (for example context:plan), but a
        // reference to one snapshot must not retain every snapshot of that name.
        let live_calls = &live;
        let nested_references = if self.internal_artifact_origins.is_empty() {
            BTreeSet::new()
        } else {
            let nested_outputs = self
                .code_mode_nested_evidence
                .iter()
                .flat_map(|(parent, results)| {
                    results.iter().filter(move |(call, _)| {
                        live_calls.contains(parent) || live_calls.contains(*call)
                    })
                })
                .map(|(_, result)| result.output.as_str());
            self.internal_artifact_references(nested_outputs)
        };
        self.internal_artifact_origins
            .retain(|id, ArtifactOrigin(call_id, _, _, _)| {
                artifacts.contains(id)
                    || nested_references.contains(id)
                    || (!call_id.starts_with("context:") && live.contains(call_id))
            });
        self.artifact_directory_members
            .retain(|id, _| self.internal_artifact_origins.contains_key(id));
        self.candidates.retain(|call_id, _| live.contains(call_id));
        self.retired_failure_pins.retain(|call_id, _| self.candidates.contains_key(call_id));
        self.observation_order
            .retain(|call_id| live.contains(call_id));
        self.untracked_consumption
            .retain(|call_id, _| live.contains(call_id));
        let live_turns = self
            .candidates
            .values()
            .filter_map(|candidate| candidate.consumed_by_generation.as_ref())
            .chain(self.untracked_consumption.values())
            .map(|generation| generation.turn_id.as_str())
            .collect::<BTreeSet<_>>();
        self.consumption_turns
            .retain(|turn_id| live_turns.contains(turn_id.as_str()));
        self.exposed_representations
            .retain(|call_id, _| live.contains(call_id));
        self.recovered_call_ids
            .retain(|call_id| live.contains(call_id));
        self.recovered_ranges
            .retain(|call_id, _| live.contains(call_id));
        self.workspace_evidence
            .retain(|call_id, _| live.contains(call_id));
        self.non_workspace_code_mode_calls
            .retain(|call_id| live.contains(call_id));
        self.code_mode_nested_evidence.retain(|parent, results| {
            if !live.contains(parent) {
                let count = results.len();
                results.retain(|call, _| live.contains(call));
                if results.len() != count
                    && let Some(candidate) = self.candidates.get_mut(parent)
                {
                    candidate.derived.checkpoint_pin.take();
                }
            }
            !results.is_empty()
        });
        self.rebuild_artifact_index();
        self.prune_recovered_artifacts();
    }

    fn scan_artifact_references(
        &self,
        items: &[ResponseItem],
        include_additional: bool,
    ) -> ArtifactReferenceScan {
        if self.candidates.is_empty() && !include_additional {
            return ArtifactReferenceScan::default();
        }
        let mut by_artifact = BTreeMap::<&str, Vec<&ToolHistoryCandidate>>::new();
        for candidate in self.candidates.values() {
            by_artifact
                .entry(&candidate.artifact_id)
                .or_default()
                .push(candidate);
        }
        let mut candidate_positions = BTreeMap::new();
        let mut additional_references: Vec<AdditionalArtifactReference> = Vec::new();
        let mut additional_positions = BTreeMap::<String, usize>::new();
        for (index, item) in items.iter().enumerate().rev() {
            let index = std::cmp::Reverse(index);
            let mut record_candidate = |candidate: &ToolHistoryCandidate, ordinal| {
                // The newest item wins. Within it, the last matching object
                // determines the original traversal ordinal used as a tie-break.
                if candidate_positions
                    .get(&candidate.call_id)
                    .is_none_or(|&(existing_index, _)| index <= existing_index)
                {
                    candidate_positions.insert(candidate.call_id.clone(), (index, ordinal));
                }
            };
            // Small producer receipts can remain inline throughout projection.
            // Their exact registered output still owns a canonical artifact;
            // compaction must not depend on first replacing it with a receipt.
            if !self.candidates.is_empty()
                && let Some((call_id, text)) = canonical_textual_output_identity(item)
                && let Some(candidate) = self.candidates.get(call_id)
                && candidate.complete
                && candidate.projection_eligible
                && sha256(text.as_bytes()) == candidate.derived.bounded_model_output_sha256
            {
                record_candidate(candidate, 0);
            }
            let Ok(value) = serde_json::to_value(item) else {
                continue;
            };
            let mut ordinal = 0;
            visit_artifact_reference_objects(&value, &mut |value, object| {
                ordinal += 1;
                if let Some(call_id) = object.get("call_id").and_then(serde_json::Value::as_str)
                    && let Some(candidate) = self.candidates.get(call_id)
                    && json_object_matches_artifact_reference(value, object, candidate)
                {
                    record_candidate(candidate, ordinal);
                }
                let Some(id) = object.get("artifact_id").and_then(serde_json::Value::as_str) else {
                    return;
                };
                if let Some(candidates) = by_artifact.get(id) {
                    for candidate in candidates {
                        if json_object_matches_artifact_reference(value, object, candidate) {
                            record_candidate(candidate, ordinal);
                        }
                    }
                }
                if include_additional {
                    let bytes = object
                        .get("canonical_bytes")
                        .or_else(|| object.get("bytes"))
                        .filter(|value| !value.is_null());
                    let sha256 = object
                        .get("canonical_sha256")
                        .or_else(|| object.get("sha256"))
                        .filter(|value| !value.is_null());
                    if let Some(&index) = additional_positions.get(id) {
                        // A newer request may name only the handle; keep the
                        // first available exact identity from earlier evidence.
                        let previous = &mut additional_references[index];
                        if previous.bytes.is_none() {
                            previous.bytes = bytes.cloned();
                        }
                        if previous.sha256.is_none() {
                            previous.sha256 = sha256.cloned();
                        }
                    } else {
                        additional_positions.insert(id.to_string(), additional_references.len());
                        additional_references.push(AdditionalArtifactReference {
                            id: id.to_string(),
                            bytes: bytes.cloned(),
                            sha256: sha256.cloned(),
                        });
                    }
                }
            });
        }
        ArtifactReferenceScan {
            candidate_positions,
            additional_references,
        }
    }

    pub fn artifact_references(&self) -> BTreeMap<String, (u64, String)> {
        self.candidates
            .values()
            .map(|candidate| {
                (
                    candidate.artifact_id.clone(),
                    candidate.artifact_reference(),
                )
            })
            .chain(
                self.internal_artifact_origins.iter().map(
                    |(id, ArtifactOrigin(_, bytes, sha, _))| (id.clone(), (*bytes, sha.clone())),
                ),
            )
            .collect()
    }

    pub fn reusable_artifact_for_origin(
        &self,
        call_id: &str,
        bytes: u64,
        sha256: &str,
    ) -> Option<String> {
        self.artifact_call_ids.iter().find_map(|(id, origin)| {
            (origin == call_id && self.artifact_identity(id) == Some((bytes, sha256)))
                .then(|| id.clone())
        })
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

    // Only proposes physical backing. The storage owner reauthenticates it;
    // new calls still receive independent handles, origins and coverage.
    pub fn source_snapshot_backing(&self, bytes: u64, sha256: &str) -> Option<String> {
        self.internal_artifact_origins.iter().find_map(|(id, ArtifactOrigin(_, size, sha, _))| {
            (*size == bytes && sha == sha256).then(|| id.clone())
        })
    }

    /// References and exact delivered selectors, not an inference of remaining
    /// user work or semantic review. Unknown/forgotten coverage stays unknown.
    pub fn retention_recovery_obligation(&self, id: &str) -> serde_json::Value {
        let identity = self.artifact_identity(id);
        let call = self.artifact_call_ids.get(id).map(String::as_str)
            .or_else(|| self.internal_artifact_origins.get(id).map(|origin| origin.0.as_str()));
        let directories = self.artifact_directory_members.iter()
            .filter(|(_, members)| members.contains(id)).map(|(directory, _)| directory)
            .collect::<Vec<_>>();
        serde_json::json!({
            "artifact_id":id,
            "reference_status":if identity.is_some() {"recorded"} else {"unknown"},
            "origin_call_id":call,
            "canonical_bytes":identity.map(|identity| identity.0),
            "canonical_sha256":identity.map(|identity| identity.1),
            "referencing_artifact_directories":directories,
            "delivered_recovery_selectors":self.recovered_artifact_selectors(id),
            "required_remaining_work":"unknown; consult original task and selectors",
            "coverage_semantics":"recorded exact delivery only, not semantic review; null is unknown",
        })
    }

    /// Point-in-time canonical history and historical delivery are different
    /// from visibility in the requesting model's most recent prompt.
    pub fn retirement_recovery_context(&self, id: &str, items: &[ResponseItem]) -> serde_json::Value {
        let mut evidence = self.retention_recovery_obligation(id);
        let call = self.artifact_call_ids.get(id);
        evidence["historical_provider_exposure"] = serde_json::to_value(
            call.and_then(|call| self.exposed_representations.get(call))
        ).unwrap_or_default();
        evidence["canonical_output_present"] = call.map(|call| items.iter().any(|item|
            canonical_textual_output_identity(item).is_some_and(|(id, _)| id == call)
        )).into();
        evidence["checkpoint_retired"] = call.map(|call| items.iter().filter_map(phase_checkpoint_ids)
            .any(|ids| ids.contains(call))).into();
        if let Some(candidate) = call.and_then(|call| self.candidates.get(call))
            .filter(|candidate| !candidate.successful)
        {
            evidence["failure_resolution_current"] =
                self.failure_resolution(candidate, &FailureResolutionIndex::default()).is_some().into();
        }
        evidence["same_evidence_already_model_visible"] = serde_json::Value::Null;
        evidence["availability_scope"] = "canonical history and historical acquisition only; current model visibility and necessity remain unknown".into();
        evidence
    }

    /// Native content acquisition is observable; semantic review/integration is
    /// not. Reuse immutable origins and the persisted recovery-range ledger.
    pub fn child_report_retrieval(&self) -> Vec<serde_json::Value> {
        self.internal_artifact_origins.iter().filter_map(|(id, origin)| {
            let report = origin.0.strip_prefix("context:child_report:")?;
            let mut parts = report.rsplitn(3, ':');
            let handoff = parts.next()?;
            let thread = parts.next()?;
            let path = parts.next()?;
            let selectors = self.recovered_artifact_selectors(id).unwrap_or_default();
            let complete = selectors.iter().any(|selector| {
                (selector["kind"] == "bytes" && selector["start"].as_u64() == Some(0)
                    && selector["end"].as_u64() == Some(origin.1))
                    || (selector["kind"] == "json_pointer" && selector["pointer"] == ""
                        && selector["semantic_value"] == true)
            });
            let retrieval = if complete { "complete" }
                else if selectors.iter().any(|selector| selector["kind"] == "forgotten_coverage") { "unknown" }
                else if selectors.is_empty() { "not_recorded" } else { "partial" };
            Some(serde_json::json!({
                "agent_path": path, "source_thread_id": thread,
                "handoff": handoff, "full_report_retrieval": retrieval,
                "integration": "not_established_by_retrieval",
                "recovery": {"tool":"read_tool_output", "arguments": {
                    "artifact_id": id, "selectors":[{"kind":"bytes", "start":0, "end":origin.1}],
                }},
                "canonical_bytes":origin.1, "canonical_sha256":origin.2,
            }))
        }).collect()
    }

    fn recovered_artifact_selectors(&self, id: &str) -> Option<&[serde_json::Value]> {
        let coverage = self.recovered_artifacts.get(id)?;
        (self.artifact_identity(id) == Some((coverage.bytes, coverage.sha256.as_str())))
            .then_some(coverage.selectors.as_slice())
    }

    fn prune_recovered_artifacts(&mut self) {
        let stale = self.recovered_artifacts.iter().filter(|&(id, coverage)| {
            self.artifact_identity(id) != Some((coverage.bytes, coverage.sha256.as_str()))
        }).map(|(id, _)| id.clone()).collect::<Vec<_>>();
        for id in stale {
            self.recovered_artifacts.remove(&id);
        }
    }

    pub fn completed_source_inspection(
        &self,
        artifact_id: &str,
        bytes: u64,
        sha256: &str,
        attempt_id: codex_agent_task_store::AttemptId,
    ) -> Option<(String, SourceInspectionOrigin)> {
        let ArtifactOrigin(call_id, size, hash, source) =
            self.internal_artifact_origins.get(artifact_id)?;
        let source = source.as_ref()?;
        if *size != bytes
            || hash != sha256
            || !source.start.matches_attempt(attempt_id)
            || self.artifact_call_ids.get(artifact_id) != Some(call_id)
            || self
                .workspace_evidence
                .get(call_id)
                .is_some_and(|evidence| !evidence.source_dependencies_current)
        {
            return None;
        }
        // Reuse the bounded recovery ledger, but never promote search hydration,
        // parsed values, legacy coverage or a requested cursor into acquisition.
        let coverage = self.recovered_artifacts.get(artifact_id)?;
        if coverage.bytes != bytes || coverage.sha256 != sha256 {
            return None;
        }
        let exact_ranges = |coverage: &RecoveredArtifactCoverage| {
            coverage.source_inspection_selectors.iter().filter_map(|selector| {
                if selector["kind"] != "bytes" {
                    return None;
                }
                let start = selector["start"].as_u64()?;
                let end = selector["end"].as_u64()?;
                (start <= end && end <= bytes).then_some((start, end))
            }).collect::<Vec<_>>()
        };
        let mut ranges = exact_ranges(coverage);
        if ranges.is_empty() {
            return None;
        }
        let covers_source = |ranges: &mut [(u64, u64)]| {
            ranges.sort_unstable();
            let mut covered = 0;
            for &(start, end) in ranges.iter() {
                if start > covered {
                    break;
                }
                covered = covered.max(end);
            }
            covered == bytes
        };
        if covers_source(&mut ranges) {
            return Some((call_id.clone(), source.clone()));
        }
        // Independent reads have distinct immutable artifact IDs. Aggregate
        // only exact delivered ranges under the same opened source identity
        // (including assignment attempt, workspace, path and environment)
        // and original-byte hash. Keep the completing artifact's call as the
        // receipt owner; the handler still checks the current file at issuance.
        for (other_id, other_coverage) in &self.recovered_artifacts {
            if other_id == artifact_id
                || other_coverage.bytes != bytes
                || other_coverage.sha256 != sha256
            {
                continue;
            }
            let Some(ArtifactOrigin(other_call, other_bytes, other_hash, Some(other_source))) =
                self.internal_artifact_origins.get(other_id)
            else {
                continue;
            };
            if *other_bytes == bytes && other_hash == sha256 && other_source == source
                && self.artifact_call_ids.get(other_id) == Some(other_call)
                && self.workspace_evidence.get(other_call)
                    .is_none_or(|evidence| evidence.source_dependencies_current)
            {
                ranges.extend(exact_ranges(other_coverage));
            }
        }
        covers_source(&mut ranges).then(|| (call_id.clone(), source.clone()))
    }

    fn artifact_pin_source_invalidated(&self, candidate: &ToolHistoryCandidate) -> bool {
        // A code-mode carrier records no dependencies of its own; its
        // workspace observation owns freshness.
        !candidate.source_dependencies_current
            || self.workspace_evidence.get(&candidate.call_id)
                .is_some_and(|observation| !observation.source_dependencies_current)
    }

    fn decorate_artifact_pin_value<'a>(
        &'a self,
        candidate: &ToolHistoryCandidate,
        mut pin: serde_json::Value,
        reverse_sources: &std::cell::OnceCell<ReverseSourceObservations<'a>>,
    ) -> serde_json::Value {
        if self.artifact_pin_source_invalidated(candidate) {
            pin["source_dependencies_current"] = false.into();
        }
        // Its receipt names no file either; without the observed paths the
        // handle cannot be matched to a source without recovering it.
        if pin["evidence"].is_null()
            && let Some(sources) = self.pin_sources(&candidate.call_id, reverse_sources)
        {
            pin["sources"] = sources;
        }
        pin
    }

    /// Prepare the final base and nested-read variants once. The nested data
    /// is derived only from the exact retained output, not observation state.
    fn checkpoint_pins<'a>(&self, candidate: &'a ToolHistoryCandidate) -> Option<&'a CheckpointPins> {
        if !candidate.artifact_pin_available() || candidate.consumed_by_generation.is_none() {
            return None;
        }
        candidate.derived.checkpoint_pin.get_or_init(|| {
            let mut pin = candidate.artifact_pin_value()?;
            let base = CheckpointPin::new(serde_json::to_string(&pin).ok()?);
            const MAX_NESTED_READS: usize = 4;
            let mut reads = Vec::new();
            let mut omitted = 0usize;
            for result in self.code_mode_nested_evidence.get(&candidate.call_id)
                .into_iter().flat_map(|nested| nested.values())
            {
                let Ok(output) = serde_json::from_str::<serde_json::Value>(&result.output) else {
                    continue;
                };
                let (Some(path), Some(hash)) = (
                    output.get("path").and_then(serde_json::Value::as_str),
                    output.get("source_sha256").and_then(serde_json::Value::as_str),
                ) else {
                    continue;
                };
                if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    continue;
                }
                if reads.len() == MAX_NESTED_READS {
                    omitted += 1;
                    continue;
                }
                let mut read = serde_json::json!({"path": path, "source_sha256": hash});
                if let Some(bytes) = output.get("canonical_bytes") {
                    read["canonical_bytes"] = bytes.clone();
                }
                reads.push(read);
            }
            pin["source_dependencies_current"] = false.into();
            let stale_base = CheckpointPin::new(serde_json::to_string(&pin).ok()?);
            if let Some(object) = pin.as_object_mut() {
                object.remove("source_dependencies_current");
            }
            let (enriched, stale_enriched) = if reads.is_empty() {
                (None, None)
            } else {
                pin["nested_reads"] = reads.into();
                if omitted > 0 {
                    pin["nested_reads_omitted"] = omitted.into();
                }
                let enriched = serde_json::to_string(&pin).ok().map(CheckpointPin::new);
                pin["source_dependencies_current"] = false.into();
                (enriched, serde_json::to_string(&pin).ok().map(CheckpointPin::new))
            };
            Some(Arc::new(CheckpointPins {
                original_model_tokens: codex_utils_output_truncation::model_token_count(candidate.bounded_model_output.as_str()),
                base,
                enriched,
                stale_base,
                stale_enriched,
            }))
        }).as_deref()
    }

    /// Require each serialized output pin to qualify on its own. A large
    /// argument stub must not make a too-small result or an oversized pin
    /// eligible. Then price the complete rewrite, including any optional stub.
    fn checkpoint_rewrite<'a>(
        &self,
        candidate: &'a ToolHistoryCandidate,
        call: Option<(usize, &'a ResponseItem)>,
    ) -> Option<CheckpointRewrite<'a>> {
        let pins = self.checkpoint_pins(candidate)?;
        let meets_savings = |original: usize, replacement: usize| {
            let saved = original.saturating_sub(replacement);
            original >= MINIMUM_RAW_TOKENS as usize
                && saved >= MINIMUM_SAVED_TOKENS as usize
                && saved.saturating_mul(100)
                    >= original.saturating_mul(MINIMUM_RELATIVE_SAVINGS_PERCENT as usize)
        };
        let (base, enriched) = if self.artifact_pin_source_invalidated(candidate) {
            (&pins.stale_base, &pins.stale_enriched)
        } else {
            (&pins.base, &pins.enriched)
        };
        if !meets_savings(pins.original_model_tokens, base.model_tokens) {
            return None;
        }
        let argument = call.and_then(|(index, item)| checkpoint_argument(index, item));
        let score = |pin: &CheckpointPin, argument: Option<&CheckpointArgument<'_>>| {
            let raw = pins.original_model_tokens
                .saturating_add(argument.map_or(0, |argument| argument.original_tokens));
            let replacement = pin.model_tokens
                .saturating_add(argument.map_or(0, |argument| argument.stub_tokens));
            let estimate = candidate.derived.bounded_model_output_tokens
                .saturating_add(argument.map_or(0, |argument| argument.estimated_savings as u64))
                .saturating_sub(pin.estimated_tokens as u64);
            (meets_savings(raw, replacement) && estimate > 0).then_some((raw, replacement, estimate))
        };
        let enriched = enriched.iter().filter(|pin| {
            meets_savings(pins.original_model_tokens, pin.model_tokens)
        });
        for pin in enriched.chain(std::iter::once(base)) {
            if let Some((original_tokens, replacement_tokens, saved_tokens_estimate)) = score(pin, argument.as_ref()) {
                return Some(CheckpointRewrite { pin, argument, original_tokens, replacement_tokens, saved_tokens_estimate });
            }
            // Omitting a low-ratio stub may preserve a previously valid pin.
            if argument.is_some()
                && let Some((original_tokens, replacement_tokens, saved_tokens_estimate)) = score(pin, None)
            {
                return Some(CheckpointRewrite { pin, argument: None, original_tokens, replacement_tokens, saved_tokens_estimate });
            }
        }
        None
    }

    /// Paths observed through a call whose own receipt names no source: a
    /// carrier's observation and nested reads, or one nested call's own read.
    fn pin_sources<'a>(
        &'a self,
        call_id: &str,
        reverse_sources: &std::cell::OnceCell<ReverseSourceObservations<'a>>,
    ) -> Option<serde_json::Value> {
        let reverse_sources = reverse_sources.get_or_init(|| {
            let mut observations = ReverseSourceObservations::new();
            for children in self.code_mode_nested_evidence.values() {
                for (child, nested) in children {
                    observations.entry(child.as_str()).or_default().push(&nested.observation);
                }
            }
            observations
        });
        let paths = self
            .workspace_evidence
            .get(call_id)
            .into_iter()
            .chain(
                self.code_mode_nested_evidence
                    .get(call_id)
                    .into_iter()
                    .flat_map(|calls| calls.values().map(|nested| &nested.observation)),
            )
            .chain(
                reverse_sources.get(call_id).into_iter().flatten().copied(),
            )
            .flat_map(|observation| observation.source_dependencies.iter())
            .map(|dependency| dependency.path.as_str())
            .collect::<BTreeSet<_>>();
        (!paths.is_empty()).then(|| {
            serde_json::json!({
                "paths": paths.iter().take(4).collect::<Vec<_>>(),
                "omitted": paths.len().saturating_sub(4),
            })
        })
    }

    pub fn artifact_recovery_directory_reusing(
        &self,
        rendered: &mut BTreeMap<String, serde_json::Value>,
    ) -> serde_json::Value {
        let reverse_sources = std::cell::OnceCell::new();
        let mut pins: Vec<serde_json::Value> = Vec::new();
        let mut positions = BTreeMap::<(String, u64, String), usize>::new();
        let mut add_pin = |identity: (String, u64, String), mut pin: serde_json::Value, candidate: bool| {
            if let Some(&index) = positions.get(&identity) {
                // Identity, retrieval and delivered selectors belong to the
                // artifact. Keep independent call evidence under its own row.
                if let Some(fields) = pin.as_object_mut() {
                    for key in [
                        "version",
                        "kind",
                        "artifact_id",
                        "bytes",
                        "sha256",
                        "retrieval",
                    ] {
                        fields.remove(key);
                    }
                }
                if let Some(observations) = pins[index]["other_observations"].as_array_mut() {
                    observations.push(pin);
                } else {
                    pins[index]["other_observations"] = serde_json::Value::Array(vec![pin]);
                }
            } else {
                if candidate
                    && let Some(ranges) = self.recovered_artifact_selectors(&identity.0)
                {
                    pin["recovered_selectors"] = serde_json::json!(ranges);
                }
                positions.insert(identity, pins.len());
                pins.push(pin);
            }
        };
        for candidate in self.candidates.values() {
            if !candidate.artifact_pin_available() {
                continue;
            }
            let Some(raw) = rendered
                .remove(&candidate.call_id)
                .or_else(|| candidate.artifact_pin_value())
            else {
                continue;
            };
            add_pin(
                (
                    candidate.artifact_id.clone(),
                    candidate.artifact_bytes,
                    candidate.artifact_sha256.clone(),
                ),
                self.decorate_artifact_pin_value(candidate, raw, &reverse_sources),
                true,
            );
        }
        // Every member still has its ordinary history owner. Flatten prior
        // directories instead of chaining superseded recovery artifacts.
        for (id, ArtifactOrigin(call_id, bytes, sha, _)) in &self.internal_artifact_origins {
            if call_id != "context:artifact_directory" {
                add_pin(
                    (id.clone(), *bytes, sha.clone()),
                    serde_json::json!({"artifact_id":id,"call_id":call_id,"bytes":bytes,"sha256":sha}),
                    false,
                );
            }
        }
        serde_json::Value::Array(pins)
    }

    /// Builds a deterministic, exact recovery sidecar for artifacts referenced by a projected
    /// prompt. Compaction appends this separately from model-authored prose so retention does not
    /// depend on the model copying a receipt byte-for-byte into its summary.
    pub fn prepare_artifact_pin_payload_for_items(&self, items: &[ResponseItem]) -> Option<PreparedArtifactPins> {
        let reverse_sources = std::cell::OnceCell::new();
        let ArtifactReferenceScan {
            candidate_positions,
            mut additional_references,
        } = self.scan_artifact_references(items, true);
        let mut candidates = candidate_positions
            .into_iter()
            .filter_map(|(call_id, index)| {
                self.candidates
                    .get(&call_id)
                    .map(|candidate| (index, candidate))
            })
            .collect::<Vec<_>>();
        candidates.sort_by_key(|(index, _)| *index);
        let mut seen = BTreeSet::new();
        enum PinReference<'a> {
            Candidate(&'a ToolHistoryCandidate),
            Internal(&'a String, &'a ArtifactOrigin),
            Additional(&'a AdditionalArtifactReference),
        }
        let mut pins = candidates
            .into_iter()
            .filter(|(_, candidate)| candidate.artifact_pin_available())
            .filter(|(_, candidate)| seen.insert(candidate.artifact_id.clone()))
            .map(|(_, candidate)| PinReference::Candidate(candidate))
            .collect::<Vec<_>>();
        let references = if self.internal_artifact_origins.is_empty() {
            BTreeSet::new()
        } else {
            self.internal_artifact_references([serde_json::to_string(items).ok()?.as_str()])
        };
        pins.extend(
            self.internal_artifact_origins
                .iter()
                .filter(|(id, _)| references.contains(*id) && seen.insert((*id).clone()))
                .map(|(id, origin)| PinReference::Internal(id, origin)),
        );
        additional_references.retain(|reference| !seen.contains(&reference.id));
        pins.extend(additional_references.iter().map(PinReference::Additional));
        let total = pins.len();
        if total == 0 {
            return None;
        }
        let mut payload = serde_json::json!({
            "version": 1,
            "kind": "tool_history_artifact_pins",
            "instruction": "Follow each reference_check and its recovery route; unavailable or mismatched references are not usable evidence. Checks are point-in-time and deliver no content. Recovered selectors record historical delivery, not semantic examination. Use read_tool_output with original selectors only when needed; preserve continuations and never replay producers to recover output.",
            "omitted_artifact_count": total,
            "omitted_detail_count": 0,
            "artifacts": [],
        });
        // Compact JSON array elements contribute only their own encoded bytes
        // and a comma. Price each trial against the already-sized envelope.
        let mut payload_bytes = serde_json::to_string(&payload).ok()?.len();
        let mut rendered_candidates = BTreeMap::new();
        let mut omitted_details = 0_usize;
        let artifacts = payload["artifacts"].as_array_mut()?;
        for reference in pins {
            if artifacts.len() == COMPACTION_ARTIFACT_PIN_MAX_ITEMS {
                break;
            }
            let comma = usize::from(!artifacts.is_empty());
            let fits = |bytes, counter_growth| {
                codex_utils_string::TokenCountEstimate::from_byte_count(
                    payload_bytes + comma + bytes + counter_growth,
                )
                .tokens() <= COMPACTION_ARTIFACT_PIN_TOKEN_BUDGET
            };
            // Nothing can follow if even the shortest possible address field
            // cannot fit. A particular large identity must not block a smaller
            // later address.
            if !fits(r#"{"artifact_id":""}"#.len(), 0) {
                break;
            }
            let mut minimum = None;
            let mut pin = match reference {
                PinReference::Candidate(candidate) => {
                    let mut identity = serde_json::json!({
                        "version": 1,
                        "kind": "tool_history_artifact_pin",
                        "artifact_id": candidate.artifact_id,
                        "bytes": candidate.artifact_bytes,
                        "sha256": candidate.artifact_sha256,
                        "successful": candidate.successful,
                    });
                    if self.artifact_pin_source_invalidated(candidate) {
                        identity["source_dependencies_current"] = false.into();
                    }
                    // This is a locator, not a claim about read or coverage
                    // completeness. The overflow directory retains the full pin.
                    identity["inline_evidence_omitted"] = true.into();
                    let bytes = serde_json::to_string(&identity).ok()?.len();
                    // The fuller forms have the same identity and invalidation
                    // fields plus call_id, tool_identity, semantic_class and
                    // evidence; even empty, these exceed the omission marker.
                    if !fits(bytes, 0) {
                        continue;
                    }
                    minimum = Some((identity, bytes));
                    let raw = candidate.artifact_pin_value()?;
                    rendered_candidates.insert(candidate.call_id.clone(), raw.clone());
                    self.decorate_artifact_pin_value(candidate, raw, &reverse_sources)
                }
                PinReference::Internal(id, ArtifactOrigin(call_id, bytes, sha, _)) => {
                    let mut pin = serde_json::json!({
                        "artifact_id": id, "call_id": call_id, "bytes": bytes, "sha256": sha,
                    });
                    if !fits(serde_json::to_string(&pin).ok()?.len(), 0) {
                        continue;
                    }
                    if let Some(sources) = self.pin_sources(call_id, &reverse_sources) {
                        pin["sources"] = sources;
                    }
                    pin
                }
                PinReference::Additional(reference) => reference.pin_value(),
            };
            if let Some(ranges) = pin["artifact_id"]
                .as_str()
                .and_then(|id| self.recovered_artifact_selectors(id))
            {
                pin["recovered_selectors"] = serde_json::json!(ranges);
            }
            // The sidecar explains retrieval once for all pins. Standalone pins
            // still carry their own instructions when projected without it.
            pin.as_object_mut()?.remove("retrieval");
            let mut bytes = serde_json::to_string(&pin).ok()?.len();
            let mut counter_growth = 0;
            if !fits(bytes, 0) {
                let next = omitted_details + 1;
                counter_growth = next.to_string().len() - omitted_details.to_string().len();
                let reduced = pin.as_object_mut()?;
                reduced.remove("recovered_selectors");
                reduced.remove("digest");
                reduced.remove("sources");
                bytes = serde_json::to_string(&pin).ok()?.len();
                if !fits(bytes, counter_growth) {
                    let Some((identity, identity_bytes)) = minimum else {
                        continue;
                    };
                    pin = identity;
                    bytes = identity_bytes;
                    if !fits(bytes, counter_growth) {
                        continue;
                    }
                }
                omitted_details = next;
            }
            payload_bytes += comma + bytes + counter_growth;
            artifacts.push(pin);
        }
        let omitted_artifacts = total - artifacts.len();
        payload["omitted_artifact_count"] = omitted_artifacts.into();
        payload["omitted_detail_count"] = omitted_details.into();
        Some(PreparedArtifactPins {
            payload,
            rendered_candidates,
            additional_references: additional_references
                .iter()
                .map(AdditionalArtifactReference::pin_value)
                .collect(),
        })
    }

    fn retain_retrievable_artifacts(
        &mut self,
        expected: &BTreeMap<String, (u64, String)>,
        live: &BTreeSet<String>,
    ) {
        self.candidates.retain(|_, candidate| {
            let reference = candidate.artifact_reference();
            live.contains(&candidate.artifact_id)
                && expected.get(&candidate.artifact_id) == Some(&reference)
        });
        self.internal_artifact_origins
            .retain(|id, ArtifactOrigin(_, bytes, sha, _)| {
                live.contains(id) && expected.get(id) == Some(&(*bytes, sha.clone()))
            });
        self.artifact_directory_members
            .retain(|id, _| self.internal_artifact_origins.contains_key(id));
        self.rebuild_artifact_index();
        let retrievable_calls = self.artifact_call_ids.values().collect::<BTreeSet<_>>();
        self.recovered_call_ids
            .retain(|call_id| retrievable_calls.contains(call_id));
        self.recovered_ranges
            .retain(|call_id, _| retrievable_calls.contains(call_id));
        self.prune_recovered_artifacts();
    }
}

fn read_tool_output_artifact_id(arguments: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(arguments)
        .ok()
        .and_then(|value| value.get("artifact_id")?.as_str().map(str::to_string))
}

fn action_bound_supersession_identity(identity: &str) -> bool {
    let mut parts = identity.rsplitn(3, ':');
    let Some(result_sha256) = parts.next() else {
        return false;
    };
    let Some(invocation_sha256) = parts.next() else {
        return false;
    };
    parts.next().is_some() && is_sha256_hex(invocation_sha256) && is_sha256_hex(result_sha256)
}

fn default_true() -> bool {
    true
}

// Serde's `skip_serializing_if` callback contract passes the field by reference.
#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_true(value: &bool) -> bool {
    *value
}

fn normalized_source_path(path: &Path) -> String {
    // The path is displayed and persisted as a locator, not a folded key.
    normalized_source_path_with_case_sensitivity(path, true)
}

/// Overlap-comparison key for an affected path. Windows file systems are
/// case-insensitive by default, so keys fold case there even though the
/// persisted locator preserves it.
fn source_path_key(path: &Path) -> String {
    normalized_source_path_with_case_sensitivity(path, cfg!(not(windows)))
}

/// The same comparison key for an already normalized locator.
pub(crate) fn source_locator_key(locator: &str) -> Cow<'_, str> {
    if cfg!(windows) {
        Cow::Owned(locator.to_ascii_lowercase())
    } else {
        Cow::Borrowed(locator)
    }
}

fn normalized_source_path_with_case_sensitivity(path: &Path, case_sensitive: bool) -> String {
    let mut lexical = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => match lexical.components().next_back() {
                Some(std::path::Component::Normal(_)) => {
                    lexical.pop();
                }
                Some(std::path::Component::ParentDir) | None if !path.is_absolute() => {
                    lexical.push(component.as_os_str());
                }
                _ => {}
            },
            _ => lexical.push(component.as_os_str()),
        }
    }
    let normalized = lexical.to_string_lossy().replace('\\', "/");

    let normalized = if case_sensitive {
        normalized
    } else {
        normalized.to_ascii_lowercase()
    };
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty() {
        normalized
    } else {
        trimmed.to_string()
    }
}

pub(crate) fn source_dependency_overlaps(dependency: &SourceDependencyV1, changed: &str) -> bool {
    let dependency_key = source_locator_key(&dependency.path);
    let dependency_path: &str = &dependency_key;
    let changed_key = source_locator_key(changed);
    let changed: &str = &changed_key;
    changed == dependency_path
        || dependency.recursive
            && changed
                .strip_prefix(dependency_path)
                .is_some_and(|suffix| dependency_path.ends_with('/') || suffix.starts_with('/'))
        || dependency_path
            .strip_prefix(changed)
            .is_some_and(|suffix| changed.ends_with('/') || suffix.starts_with('/'))
}

/// `affected_paths` holds `source_path_key` values.
fn affected_paths_overlap_dependency(
    affected_paths: &BTreeSet<String>,
    dependency: &SourceDependencyV1,
) -> bool {
    let dependency_key = source_locator_key(&dependency.path);
    let dependency_path: &str = &dependency_key;
    if affected_paths.contains(dependency_path) {
        return true;
    }
    if dependency.recursive {
        let descendant_prefix = format!("{}/", dependency_path.trim_end_matches('/'));
        if affected_paths
            .range(descendant_prefix.clone()..)
            .next()
            .is_some_and(|path| path.starts_with(&descendant_prefix))
        {
            return true;
        }
    }

    let mut ancestor = dependency_path;
    while let Some((parent, _)) = ancestor.rsplit_once('/') {
        if affected_paths.contains(parent) {
            return true;
        }
        if parent.is_empty() {
            return affected_paths.contains("/");
        }
        ancestor = parent;
    }
    false
}

/// Validate the replacement references without removing protections owned by
/// the prior durable ledger. Callers release obsolete protections only after
/// the replacement ledger has committed.
pub async fn prepare_tool_history_state(
    codex_home: &std::path::Path,
    thread_id: &str,
    mut state: ToolHistoryState,
) -> Result<ToolHistoryState, String> {
    let expected = state.artifact_references();
    let live = codex_tool_artifacts::protect_retrievable_tool_history_artifacts(
        codex_home,
        thread_id,
        expected.clone(),
    )
    .await?;
    // The verifier excludes only definitively invalid references. Temporary
    // verification/protection failures return above, preserving the committed
    // ledger and pins; an expired receipt must not block healthy siblings.
    state.retain_retrievable_artifacts(&expected, &live);
    Ok(state)
}

pub async fn remint_tool_history_state_for_fork(
    codex_home: &std::path::Path,
    source_thread_id: &str,
    target_thread_id: &str,
    mut state: ToolHistoryState,
) -> Result<(ToolHistoryState, usize), String> {
    state = persistence::copy_operation_attempt_archive(
        codex_home, source_thread_id, target_thread_id, state,
    ).await?;
    let workspace_evidence = state.workspace_evidence;
    let non_workspace_code_mode_calls = state.non_workspace_code_mode_calls;
    let mut code_mode_nested_evidence = state.code_mode_nested_evidence;
    let mut reminted_identities = BTreeSet::<(String, u64, String)>::new();
    let mut reminted_candidates = BTreeMap::new();
    let mut dropped_candidates = 0_usize;
    for (call_id, mut candidate) in state.candidates {
        let identity = (
            candidate.artifact_id.clone(),
            candidate.artifact_bytes,
            candidate.artifact_sha256.clone(),
        );
        if !reminted_identities.contains(&identity) {
            if let Err(err) = remint_tool_history_artifact_for_thread(
                codex_home,
                source_thread_id,
                target_thread_id,
                &identity.0,
                identity.1,
                &identity.2,
            )
            .await
            {
                tracing::warn!(target: "codex_core::tool_history",
                    call_id,
                    source_thread_id,
                    target_thread_id,
                    "failed to remint completed-tool artifact for fork: {err}"
                );
                dropped_candidates = dropped_candidates.saturating_add(1);
                continue;
            }
            reminted_identities.insert(identity);
        }
        candidate.refresh_derived();
        reminted_candidates.insert(call_id, candidate);
    }
    let mut internal_artifact_origins = BTreeMap::new();
    for (id, ArtifactOrigin(call_id, bytes, sha, _)) in state.internal_artifact_origins {
        let identity = (id.clone(), bytes, sha.clone());
        if !reminted_identities.contains(&identity) {
            if let Err(err) = remint_tool_history_artifact_for_thread(
                codex_home,
                source_thread_id,
                target_thread_id,
                &id,
                bytes,
                &sha,
            )
            .await
            {
                tracing::warn!(target: "codex_core::tool_history", %err, "failed to remint internal artifact");
                dropped_candidates += 1;
                for results in code_mode_nested_evidence.values_mut() {
                    results.retain(|_, result| !result.output.contains(&id));
                }
                continue;
            }
            reminted_identities.insert(identity);
        }
        // A fork is a different assignment/consumer, not new acquisition.
        internal_artifact_origins.insert(id, ArtifactOrigin(call_id, bytes, sha, None));
    }
    let recovered_artifacts = state
        .recovered_artifacts
        .into_iter()
        .filter(|(id, coverage)| {
            reminted_identities.contains(&(id.clone(), coverage.bytes, coverage.sha256.clone()))
        })
        .collect();
    let mut reminted_state = ToolHistoryState {
        operation_attempts: state.operation_attempts,
        candidates: reminted_candidates,
        observation_order: state.observation_order,
        untracked_consumption: state.untracked_consumption,
        consumption_turns: state.consumption_turns,
        exposed_representations: state.exposed_representations,
        retired_failure_pins: state.retired_failure_pins,
        recovered_call_ids: state.recovered_call_ids,
        recovered_ranges: state.recovered_ranges,
        recovered_artifacts,
        workspace_evidence,
        non_workspace_code_mode_calls,
        code_mode_nested_evidence,
        internal_artifact_origins,
        artifact_directory_members: state.artifact_directory_members,
        artifact_call_ids: BTreeMap::new(),

    };
    reminted_state.rebuild_artifact_index();
    Ok((reminted_state, dropped_candidates))
}

fn visit_artifact_reference_objects(
    value: &serde_json::Value,
    visit: &mut impl FnMut(&serde_json::Value, &serde_json::Map<String, serde_json::Value>),
) {
    match value {
        serde_json::Value::String(text) => {
            let text = text
                .strip_prefix("<completed_phase_checkpoint>\n")
                .and_then(|text| text.strip_suffix("\n</completed_phase_checkpoint>"))
                .unwrap_or(text);
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
                visit_artifact_reference_objects(&value, visit);
            }
        }
        serde_json::Value::Array(values) => {
            for value in values {
                visit_artifact_reference_objects(value, visit);
            }
        }
        serde_json::Value::Object(object) => {
            visit(value, object);
            for value in object.values() {
                visit_artifact_reference_objects(value, visit);
            }
        }
        _ => {}
    }
}

fn json_object_matches_artifact_reference(
    value: &serde_json::Value,
    values: &serde_json::Map<String, serde_json::Value>,
    candidate: &ToolHistoryCandidate,
) -> bool {
    if values.contains_key("receipt_id")
        && (values.contains_key("artifact") || values.contains_key("artifact_id"))
        && ToolHistoryReceipt::deserialize(value)
            .is_ok_and(|receipt| candidate.matches_parsed_receipt(&receipt))
    {
        return true;
    }

    values
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|kind| kind == "tool_history_artifact_pin")
        && ToolHistoryArtifactPinV1::deserialize(value).is_ok_and(|pin| {
            pin.version == 1
                && pin.artifact_id == candidate.artifact_id
                && pin.bytes == candidate.artifact_bytes
                && pin.sha256 == candidate.artifact_sha256
        })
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

fn tool_argument_text(item: &ResponseItem) -> Option<&str> {
    match item {
        ResponseItem::FunctionCall { arguments, .. } => Some(arguments),
        ResponseItem::CustomToolCall { input, .. } => Some(input),
        _ => None,
    }
}

fn checkpoint_argument(index: usize, item: &ResponseItem) -> Option<CheckpointArgument<'_>> {
    let (call_id, original, function) = match item {
        ResponseItem::FunctionCall { call_id, arguments, .. } => (call_id, arguments, true),
        ResponseItem::CustomToolCall { call_id, input, .. } => (call_id, input, false),
        _ => return None,
    };
    if original.len() <= ARGUMENT_STUB_MIN_BYTES {
        return None;
    }
    // Exact original arguments remain in the durable rollout, recoverable via
    // context:resume-state, rather than being rewritten in canonical history.
    let sha256 = sha256(original.as_bytes());
    let bytes = original.len();
    let stub = if function {
        serde_json::json!({"evicted_arguments": {
            "call_id": call_id, "bytes": bytes, "sha256": sha256,
            "restore": "read_file path=context:resume-state with resume_filter.call_id",
        }}).to_string()
    } else {
        format!("/* evicted_arguments call_id={call_id} bytes={bytes} sha256={sha256} restore: read_file path=context:resume-state with resume_filter.call_id */")
    };
    let estimated_savings = approx_token_count(original).checked_sub(approx_token_count(&stub))?;
    let original_tokens = codex_utils_output_truncation::model_token_count(original);
    let stub_tokens = codex_utils_output_truncation::model_token_count(&stub);
    (estimated_savings > 0 && original_tokens > stub_tokens).then_some(CheckpointArgument {
        index, original, sha256, stub, original_tokens, stub_tokens, estimated_savings,
    })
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

fn replace_model_visible_output_text(body: &mut FunctionCallOutputBody, replacement: String) {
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

pub fn response_item_has_valid_tool_history_receipt(item: &ResponseItem) -> bool {
    let Some((call_id, text)) = textual_output_identity(item) else {
        return false;
    };
    let Ok(receipt) = serde_json::from_str::<ToolHistoryReceipt>(text) else {
        return false;
    };
    receipt.is_valid_for_call(call_id)
}

pub fn substitutions_overlap_items<'a>(
    substitutions: &[ToolHistorySubstitution],
    mut item_at: impl FnMut(usize) -> Option<&'a ResponseItem>,
) -> bool {
    substitutions.iter().any(|substitution| {
        item_at(substitution.item_index)
            .and_then(textual_output_identity)
            .is_some_and(|(call_id, text)| {
                call_id == substitution.call_id
                    && sha256(text.as_bytes()) == substitution.bounded_output_sha256
            })
    })
}

pub fn substitutions_match_items<'a>(
    substitutions: &[ToolHistorySubstitution],
    mut item_at: impl FnMut(usize) -> Option<&'a ResponseItem>,
) -> bool {
    substitutions.iter().all(|substitution| {
        item_at(substitution.item_index)
            .and_then(textual_output_identity)
            .is_some_and(|(call_id, text)| {
                let receipt_id_matches = serde_json::from_str::<ToolHistoryReceipt>(text)
                    .is_ok_and(|receipt| receipt.receipt_id() == substitution.receipt_id);
                call_id == substitution.call_id
                    && sha256(text.as_bytes()) == substitution.substituted_output_sha256
                    && receipt_id_matches
            })
    })
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn receipt_id_for(
    call_id: &str,
    artifact_sha256: &str,
    tool_identity: &str,
    semantic_class: &str,
    artifact_bytes: u64,
) -> String {
    format!(
        "thr1-{}",
        &hex::encode(Sha256::digest(
            format!(
                "{call_id}:{artifact_sha256}:{tool_identity}:{semantic_class}:{artifact_bytes}"
            )
            .as_bytes()
        ))[..16]
    )
}

#[allow(clippy::too_many_arguments)]
#[expect(
    clippy::expect_used,
    reason = "receipt identity serializes only strings, integers, booleans and JSON values into an infallible Vec sink; a fallback hash would alias distinct receipts"
)]
pub fn tool_search_receipt_id(
    call_id: &str,
    status: &str,
    execution: &str,
    arguments: &serde_json::Value,
    result_set_sha256: &str,
    result_count: usize,
    callable_count: Option<usize>,
    omitted_result_count: Option<usize>,
    complete: bool,
    omitted_identity_count: usize,
    ordered_tool_identities: &[String],
) -> String {
    // Versioned positional encoding avoids cloning the argument object and
    // every identity into a temporary JSON map on each bounded-prefix trial.
    let semantic_identity = serde_json::to_vec(&(
        call_id,
        status,
        execution,
        arguments,
        result_set_sha256,
        result_count,
        omitted_result_count,
        complete,
        omitted_identity_count,
        ordered_tool_identities,
    ))
    .expect("tool search receipt fields serialize");
    match callable_count {
        None => format!("tsr2-{}", &sha256(&semantic_identity)[..16]),
        Some(count) => {
            let mut bytes = semantic_identity;
            bytes.extend_from_slice(format!(":callables:{count}").as_bytes());
            format!("tsr3-{}", &sha256(&bytes)[..16])
        }
    }
}

pub(crate) fn item_call_id(item: &ResponseItem) -> Option<&str> {
    match item {
        ResponseItem::FunctionCall { call_id, .. }
        | ResponseItem::CustomToolCall { call_id, .. }
        | ResponseItem::FunctionCallOutput { call_id, .. }
        | ResponseItem::CustomToolCallOutput { call_id, .. } => Some(call_id),
        ResponseItem::LocalShellCall {
            call_id: Some(call_id),
            ..
        }
        | ResponseItem::ToolSearchCall {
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

pub fn tool_observes_workspace(tool_identity: &str) -> bool {
    matches!(
        tool_identity,
        "exec_command"
            | "shell_command"
            | "unified_exec"
            | "write_stdin"
            | "cargo_test"
            | "read_file"
            | "list_files"
    )
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkspaceCallClassification {
    pub observes_workspace: bool,
    pub workspace_cwd: PathBuf,
    pub source_dependencies: BTreeSet<SourceDependencyV1>,
    pub source_scope_complete: bool,
}

/// Use the frozen selected executor's cwd. Native expansion requires the caller
/// to prove host-native filesystem custody and full read authority; otherwise
/// dependency scope stays unknown without changing pure mutation classification.
pub fn classify_workspace_tool_call(
    tool_identity: &str,
    payload: &ToolPayload,
    default_cwd: &Path,
    allow_native_filesystem_reads: bool,
) -> WorkspaceCallClassification {
    if !tool_observes_workspace(tool_identity) {
        return WorkspaceCallClassification {
            observes_workspace: false,
            workspace_cwd: default_cwd.to_path_buf(),
            source_dependencies: BTreeSet::new(),
            source_scope_complete: false,
        };
    }
    let arguments = workspace_call_arguments(payload);
    classify_workspace_tool_call_from_arguments(
        tool_identity,
        arguments.as_ref(),
        default_cwd,
        allow_native_filesystem_reads,
    )
}

fn classify_workspace_tool_call_from_arguments(
    tool_identity: &str,
    arguments: Option<&serde_json::Value>,
    default_cwd: &Path,
    allow_native_filesystem_reads: bool,
) -> WorkspaceCallClassification {
    let observes_workspace = workspace_call_observes_from_arguments(tool_identity, arguments);
    let workspace_cwd = arguments.map_or_else(
        || default_cwd.to_path_buf(),
        |arguments| workspace_cwd_from_arguments(arguments, default_cwd),
    );
    let mut source_scope_complete = true;
    let source_dependencies = arguments.map_or_else(BTreeSet::new, |arguments| {
        source_dependencies_from_arguments(
            tool_identity,
            arguments,
            &workspace_cwd,
            &mut source_scope_complete,
            allow_native_filesystem_reads,
        )
    });
    source_scope_complete &= !source_dependencies.is_empty();
    WorkspaceCallClassification {
        observes_workspace,
        workspace_cwd,
        source_dependencies,
        source_scope_complete,
    }
}

fn tool_call_observes_workspace_parts(tool_identity: &str, arguments: &str) -> bool {
    if !tool_observes_workspace(tool_identity) {
        return false;
    }
    let arguments = serde_json::from_str(arguments).ok();
    workspace_call_observes_from_arguments(tool_identity, arguments.as_ref())
}

/// Blocking-lane admission wrapper with the same authority contract as
/// [classify_workspace_tool_call].
pub async fn classify_workspace_tool_call_at_admission(
    tool_identity: String,
    payload: ToolPayload,
    default_cwd: PathBuf,
    allow_native_filesystem_reads: bool,
) -> Result<(WorkspaceCallClassification, bool), tokio::task::JoinError> {
    if !tool_observes_workspace(&tool_identity) {
        return Ok((
            classify_workspace_tool_call(
                &tool_identity,
                &payload,
                &default_cwd,
                allow_native_filesystem_reads,
            ),
            false,
        ));
    }
    // Only bounded, potentially inline calls are parsed on the async thread.
    // Keep the parsed value (including parse failure) for the normal lane.
    let arguments = (matches!(tool_identity.as_str(), "read_file" | "write_stdin")
        && matches!(&payload, ToolPayload::Function { arguments } if arguments.len() <= 64 * 1024))
    .then(|| workspace_call_arguments(&payload));
    if let Some(Some(arguments)) = arguments.as_ref() {
        let inline = match tool_identity.as_str() {
            "read_file" => {
                arguments
                    .get("environment_id")
                    .is_none_or(serde_json::Value::is_null)
                    && !workspace_call_observes_from_arguments("read_file", Some(arguments))
            }
            "write_stdin" => {
                // Process control and polls need no shell analysis. A poll
                // still follows the existing conservative workspace observation.
                // Leave malformed session IDs and extra command fields on the
                // normal lane (except the existing termination fast path).
                (write_stdin_is_termination(arguments)
                    || write_stdin_is_poll(arguments))
                    && ["program", "command", "cmd", "script_body"]
                        .iter()
                        .all(|&key| arguments.get(key).is_none())
            }
            _ => false,
        };
        if inline {
            return Ok((
                classify_workspace_tool_call_from_arguments(
                    &tool_identity,
                    Some(arguments),
                    &default_cwd,
                    allow_native_filesystem_reads,
                ),
                false,
            ));
        }
    }
    codex_command_analysis::run_blocking_command_analysis(move || {
        let arguments = arguments.unwrap_or_else(|| workspace_call_arguments(&payload));
        let classification = classify_workspace_tool_call_from_arguments(
            &tool_identity,
            arguments.as_ref(),
            &default_cwd,
            allow_native_filesystem_reads,
        );
        let read_only = matches!(tool_identity.as_str(), "exec_command" | "shell_command")
            && arguments
                .as_ref()
                .and_then(|arguments| {
                    if command_has_environment_overrides(&arguments) {
                        return None;
                    }
                    // String commands execute in a shell. Do not flatten away
                    // expansion, redirection, or the selected shell dialect.
                    if arguments.get("program").is_some()
                        || ["command", "cmd", "script_body"]
                            .iter()
                            .any(|key| arguments.get(key).is_some_and(serde_json::Value::is_array))
                    {
                        dependency_command(&arguments).map(|(command, _)| (command, None))
                    } else {
                        dependency_shell_command(&arguments)
                    }
                })
                .is_some_and(|(command, _)| {
                    matches!(
                        codex_command_analysis::command_mutation::command_mutation(
                            &command,
                            Some(&classification.workspace_cwd),
                        ),
                        codex_command_analysis::command_mutation::CommandMutation::ReadOnly
                    )
                });
        (classification, read_only)
    })
    .await
}

fn workspace_call_arguments(payload: &ToolPayload) -> Option<serde_json::Value> {
    let ToolPayload::Function { arguments } = payload else {
        return None;
    };
    serde_json::from_str(arguments).ok()
}

fn write_stdin_is_termination(arguments: &serde_json::Value) -> bool {
    arguments
        .get("terminate")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
}

fn write_stdin_is_poll(arguments: &serde_json::Value) -> bool {
    arguments
        .get("session_id")
        .and_then(serde_json::Value::as_u64)
        .is_some_and(|id| u32::try_from(id).is_ok())
        && arguments
            .get("chars")
            .is_none_or(|chars| chars.as_str() == Some(""))
        && arguments
            .get("close_stdin")
            .is_none_or(|close| close.as_bool() == Some(false))
}

fn workspace_call_observes_from_arguments(
    tool_identity: &str,
    arguments: Option<&serde_json::Value>,
) -> bool {
    let Some(arguments) = arguments else {
        return true;
    };
    // Termination is process control, not a new workspace read. Its existing
    // process owns output provenance; observing here would reacquire the read
    // gate that cancellation deliberately bypasses.
    if tool_identity == "write_stdin" && write_stdin_is_termination(arguments) {
        return false;
    }
    if tool_identity == "read_file" {
        return !arguments
            .get("path")
            .or_else(|| arguments.get("file_path"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|path| {
                path.starts_with(codex_core_skills::SKILL_CATALOG_LOCATOR_PREFIX)
                    || path.starts_with("context:unsettled-tools/")
                    || path == crate::RESUME_STATE_LOCATOR
                    || path == crate::context::desktop_instructions::LOCATOR
                    || path == crate::MULTI_AGENT_USAGE_HINT_LOCATOR
                    || path == crate::TURN_DIFF_LOCATOR
            });
    }
    let Some((command, _)) = dependency_command(arguments) else {
        return true;
    };
    // An uncertain command can read repository files. Only a known writer
    // can skip observation; mutation tracking still handles uncertain writes.
    !matches!(
        codex_command_analysis::command_mutation::command_mutation(&command, None),
        codex_command_analysis::command_mutation::CommandMutation::KnownMutation { .. }
    ) && !codex_command_analysis::command_mutation::command_reads_repository_history(&command)
}

/// Reuses parsed arguments under [classify_workspace_tool_call]'s native-read
/// authority contract. An empty result is unscoped, not proof of no file reads.
pub fn source_dependencies_for_tool_call_with_parsed_arguments(
    tool_identity: &str,
    payload: &ToolPayload,
    parsed_arguments: Option<&serde_json::Value>,
    default_cwd: &Path,
    allow_native_filesystem_reads: bool,
) -> BTreeSet<SourceDependencyV1> {
    if !tool_observes_workspace(tool_identity) {
        return BTreeSet::new();
    }
    let owned_arguments = parsed_arguments
        .is_none()
        .then(|| workspace_call_arguments(payload))
        .flatten();
    let arguments = parsed_arguments.or(owned_arguments.as_ref());
    let Some(arguments) = arguments else {
        return BTreeSet::new();
    };
    let cwd = workspace_cwd_from_arguments(arguments, default_cwd);
    source_dependencies_from_arguments(
        tool_identity,
        arguments,
        &cwd,
        &mut false,
        allow_native_filesystem_reads,
    )
}

fn source_dependencies_from_arguments(
    tool_identity: &str,
    arguments: &serde_json::Value,
    cwd: &Path,
    source_scope_complete: &mut bool,
    allow_native_filesystem_reads: bool,
) -> BTreeSet<SourceDependencyV1> {
    if !allow_native_filesystem_reads {
        // This set is unscoped/unknown, not proof of an empty read. Existing
        // invalidation treats it conservatively, including inputs outside cwd.
        // Do not parse native manifests/configuration before backend authority.
        *source_scope_complete = false;
        return BTreeSet::new();
    }
    if matches!(tool_identity, "exec_command" | "shell_command")
        && command_has_environment_overrides(arguments)
    {
        *source_scope_complete = false;
        return BTreeSet::from([SourceDependencyV1::new(cwd, true)]);
    }
    if matches!(tool_identity, "read_file" | "list_files") {
        let Some(path) = arguments
            .get("path")
            .or_else(|| {
                (tool_identity == "read_file")
                    .then(|| arguments.get("file_path"))
                    .flatten()
            })
            .and_then(serde_json::Value::as_str)
        else {
            return BTreeSet::new();
        };
        if path.starts_with(codex_core_skills::SKILL_CATALOG_LOCATOR_PREFIX)
            || path.starts_with("context:unsettled-tools/")
            || path == crate::RESUME_STATE_LOCATOR
            || path == crate::context::desktop_instructions::LOCATOR
            || path == crate::MULTI_AGENT_USAGE_HINT_LOCATOR
            || path == crate::TURN_DIFF_LOCATOR
        {
            return BTreeSet::new();
        }
        // A selected environment can have a different cwd or path convention.
        // Keep its evidence conservative until classification has that context.
        if arguments
            .get("environment_id")
            .is_some_and(|id| !id.is_null())
        {
            return BTreeSet::new();
        }
        return codex_utils_path_uri::PathUri::from_host_native_path(cwd)
            .ok()
            .and_then(|cwd| cwd.join(path).ok())
            .and_then(|path| path.to_abs_path().ok())
            .map(|path| {
                BTreeSet::from([SourceDependencyV1::new(
                    path.as_path(),
                    tool_identity == "list_files",
                )])
            })
            .unwrap_or_default();
    }
    if tool_identity == "cargo_test" {
        *source_scope_complete = false;
        return cargo_test_dependencies(arguments, cwd);
    }
    if let Some((command, shell_type, shell_string)) = dependency_search_command(arguments) {
        use codex_command_analysis::command_preflight::infer_direct_shell_type;
        use codex_command_analysis::command_preflight::rg_argv_commands;
        let shell_type = shell_type.or_else(|| infer_direct_shell_type(&command));
        let may_expand = shell_string || shell_type.is_some();
        match rg_argv_commands(&command, shell_type) {
            Ok(commands) if !commands.is_empty() => {
                // Reuse the already parsed argv for quoted paths and batches of
                // reads. Every command must have a known scope: retaining only
                // part of an opaque batch could preserve stale evidence. Pure
                // pipeline stages and host queries read no workspace files, so
                // they neither add a scope nor make the batch opaque; a search
                // and a file read in one batch both keep their scopes.
                let mut dependencies = BTreeSet::new();
                for index in 0..commands.len() {
                    // These parsers retain cmd expansions and bare POSIX word
                    // escapes rather than resolving them to literal paths.
                    // Only a shell can expand these words. Direct argv has
                    // already supplied literal arguments even if they contain
                    // dollars or percent signs.
                    if may_expand && commands[index].iter().any(|arg| {
                        arg.contains('$')
                            || match shell_type {
                                None => arg.contains('%'),
                                Some(codex_shell_command::shell_detect::ShellType::Cmd) => {
                                    arg.contains(['%', '!'])
                                }
                                Some(
                                    codex_shell_command::shell_detect::ShellType::Bash
                                    | codex_shell_command::shell_detect::ShellType::Zsh
                                    | codex_shell_command::shell_detect::ShellType::Sh,
                                ) => arg.contains('\\'),
                                _ => false,
                            }
                    }) {
                        return BTreeSet::new();
                    }
                    match plain_command_source_dependencies(
                        &commands,
                        index,
                        shell_type,
                        cwd,
                        source_scope_complete,
                    ) {
                        PlainCommandDependencies::Transparent => {}
                        PlainCommandDependencies::Scoped(scoped) => dependencies.extend(scoped),
                        PlainCommandDependencies::Unknown => return BTreeSet::new(),
                    }
                }
                return dependencies;
            }
            Err(_) => {
                *source_scope_complete = false;
                return BTreeSet::from([SourceDependencyV1::new(cwd, true)]);
            }
            Ok(_) => {}
        }
    }
    let Some((command, _)) = dependency_command(arguments) else {
        return BTreeSet::new();
    };
    dependencies_for_command(&command, cwd, source_scope_complete)
}


fn cargo_test_dependencies(
    arguments: &serde_json::Value,
    cwd: &Path,
) -> BTreeSet<SourceDependencyV1> {
    if arguments
        .get("cargo_args")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|args| {
            args.iter()
                .filter_map(serde_json::Value::as_str)
                .take_while(|arg| *arg != "--")
                .any(|arg| arg == "--config" || arg.starts_with("--config="))
        })
    {
        // CLI configuration may replace sources outside the discovered graph.
        return BTreeSet::new();
    }
    let package = arguments
        .get("package")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .or_else(|| cargo_test_package_from_args(arguments));
    cargo_package_dependencies(package.as_deref(), cwd)
}

fn cargo_package_dependencies<'a>(
    packages: impl IntoIterator<Item = &'a str>,
    cwd: &Path,
) -> BTreeSet<SourceDependencyV1> {
    let mut packages = packages.into_iter().peekable();
    if packages.peek().is_none() {
        // A workspace-wide run can include path dependencies outside cwd.
        // Without a selected package graph, its source scope is unknown.
        return BTreeSet::new();
    };
    let workspace = match cargo_workspace_root(cwd) {
        Ok(Some(workspace)) => workspace,
        Ok(None) => {
            let Ok(manifest) = std::fs::read_to_string(cwd.join("Cargo.toml")) else {
                return BTreeSet::new();
            };
            CargoWorkspaceRoot {
                path: cwd.to_path_buf(),
                manifest: Some(CargoManifestRecord::new(manifest)),
            }
        }
        Err(_) => return BTreeSet::new(),
    };
    let workspace_graph =
        cargo_workspace_graph_with_root_manifest(&workspace.path, workspace.manifest);
    if !workspace_graph.complete {
        // A partial graph cannot prove that an external edit is disjoint.
        return BTreeSet::new();
    }
    let Some(package_roots) = packages
        .map(|package| workspace_graph.packages.get(package))
        .collect::<Option<Vec<_>>>()
    else {
        return BTreeSet::new();
    };
    let mut dependencies = BTreeSet::from([
        SourceDependencyV1::new(&workspace.path.join("Cargo.toml"), false),
        SourceDependencyV1::new(&workspace.path.join("Cargo.lock"), false),
    ]);
    // Cargo also loads configuration from its home, which need not be an
    // ancestor of cwd. Relative CARGO_HOME values are relative to the invocation.
    let cargo_home = std::env::var_os("CARGO_HOME")
        .filter(|value| !value.is_empty())
        .map(|path| cwd.join(path))
        .or_else(|| std::env::home_dir().map(|home| home.join(".cargo")));
    let Some(config_dependencies) = cargo_configuration_dependencies(cwd, cargo_home.as_deref())
    else {
        return BTreeSet::new();
    };
    dependencies.extend(config_dependencies);
    // Track absent rustup files too, so creating one invalidates old proof.
    for directory in cwd.ancestors() {
        for input in ["rust-toolchain", "rust-toolchain.toml"] {
            dependencies.insert(SourceDependencyV1::new(&directory.join(input), false));
        }
    }
    let mut visited = BTreeSet::new();
    for package_root in package_roots {
        if !collect_cargo_package_dependencies(
            package_root,
            &workspace_graph,
            &mut visited,
            &mut dependencies,
        ) {
            // A partial graph cannot prove that an external edit is disjoint.
            // Empty dependencies use the existing unknown-scope invalidation path.
            return BTreeSet::new();
        }
    }
    dependencies
}

fn cargo_configuration_dependencies(
    cwd: &Path,
    cargo_home: Option<&Path>,
) -> Option<BTreeSet<SourceDependencyV1>> {
    let cargo_home = cargo_home?;
    let directories = cwd
        .ancestors()
        .map(|directory| directory.join(".cargo"))
        .chain([cargo_home.to_path_buf()])
        .collect::<BTreeSet<_>>();
    let mut dependencies = BTreeSet::new();
    for directory in directories {
        for input in ["config", "config.toml"] {
            let path = directory.join(input);
            dependencies.insert(SourceDependencyV1::new(&path, false));
            match std::fs::read_to_string(&path) {
                Ok(source) => {
                    let config = toml::from_str::<toml::Value>(&source).ok()?;
                    if cargo_has_local_source_overrides(&config) {
                        return None;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return None,
            }
        }
    }
    Some(dependencies)
}

/// A declaration is not Cargo's resolved graph. Local replacements can add
/// external inputs even when the selected package declares a registry source.
fn cargo_has_local_source_overrides(value: &toml::Value) -> bool {
    value
        .get("paths")
        .is_some_and(|paths| paths.as_array().is_none_or(|paths| !paths.is_empty()))
        || value
            .get("source")
            .and_then(toml::Value::as_table)
            .into_iter()
            .flat_map(|sources| sources.values())
            .any(|source| {
                source.get("directory").is_some() || source.get("local-registry").is_some()
            })
        || value
            .get("patch")
            .and_then(toml::Value::as_table)
            .into_iter()
            .flat_map(|sources| sources.values())
            .filter_map(toml::Value::as_table)
            .flat_map(|dependencies| dependencies.values())
            .any(|dependency| dependency.get("path").is_some())
        || value
            .get("replace")
            .and_then(toml::Value::as_table)
            .into_iter()
            .flat_map(|dependencies| dependencies.values())
            .any(|dependency| dependency.get("path").is_some())
}

fn cargo_test_package_from_args(arguments: &serde_json::Value) -> Option<String> {
    let args = arguments.get("cargo_args")?.as_array()?;
    let args = args
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect::<Vec<_>>();
    args.windows(2)
        .find(|pair| matches!(pair[0], "-p" | "--package"))
        .map(|pair| pair[1].to_string())
        .or_else(|| {
            args.iter()
                .find_map(|arg| arg.strip_prefix("--package=").map(str::to_string))
        })
}

struct CargoWorkspaceRoot {
    path: PathBuf,
    manifest: Option<CargoManifestRecord>,
}

fn cargo_workspace_root(cwd: &Path) -> std::io::Result<Option<CargoWorkspaceRoot>> {
    for root in cwd.ancestors() {
        let manifest = match std::fs::read_to_string(root.join("Cargo.toml")) {
            Ok(manifest) => CargoManifestRecord::new(manifest),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if manifest
            .parsed
            .as_ref()
            .is_some_and(|parsed| parsed.get("workspace").is_some())
        {
            return Ok(Some(CargoWorkspaceRoot {
                path: root.to_path_buf(),
                manifest: Some(manifest),
            }));
        }
    }
    Ok(None)
}

#[derive(Clone, Debug)]
struct CargoManifestRecord {
    source: String,
    parsed: Option<toml::Value>,
}

impl CargoManifestRecord {
    fn new(source: String) -> Self {
        let parsed = toml::from_str::<toml::Value>(&source).ok();
        Self { source, parsed }
    }
}

#[derive(Debug, Default)]
struct CargoWorkspaceGraph {
    workspace_root: PathBuf,
    complete: bool,
    packages: BTreeMap<String, PathBuf>,
    manifests: BTreeMap<PathBuf, CargoManifestRecord>,
}

fn cargo_workspace_graph_with_root_manifest(
    workspace_root: &Path,
    root_manifest: Option<CargoManifestRecord>,
) -> CargoWorkspaceGraph {
    cargo_workspace_graph_with_manifest_reader(workspace_root, root_manifest, |path| {
        std::fs::read_to_string(path).ok()
    })
}

fn cargo_workspace_graph_with_manifest_reader(
    workspace_root: &Path,
    root_manifest: Option<CargoManifestRecord>,
    mut read_manifest: impl FnMut(&Path) -> Option<String>,
) -> CargoWorkspaceGraph {
    let workspace_root =
        dunce::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let mut manifest_cache = BTreeMap::new();
    manifest_cache.insert(workspace_root.join("Cargo.toml"), root_manifest);
    cargo_workspace_graph_with_manifest_cache(
        &workspace_root,
        &mut manifest_cache,
        &mut read_manifest,
    )
}

fn cargo_workspace_graph_with_manifest_cache(
    workspace_root: &Path,
    manifest_cache: &mut BTreeMap<PathBuf, Option<CargoManifestRecord>>,
    read_manifest: &mut impl FnMut(&Path) -> Option<String>,
) -> CargoWorkspaceGraph {
    let workspace_root =
        dunce::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let mut graph = CargoWorkspaceGraph {
        workspace_root: workspace_root.clone(),
        complete: true,
        ..Default::default()
    };
    let mut pending = vec![workspace_root.to_path_buf()];
    let root_manifest = cached_cargo_manifest(
        &workspace_root.join("Cargo.toml"),
        manifest_cache,
        read_manifest,
    );
    let root_parsed = root_manifest
        .as_ref()
        .and_then(|manifest| manifest.parsed.as_ref());
    graph.complete = root_parsed.is_some_and(|root| !cargo_has_local_source_overrides(root));
    if !graph.complete {
        return graph;
    }
    if let Some(workspace) = root_parsed.and_then(|parsed| parsed.get("workspace")) {
        if let Some(members) = workspace.get("members").and_then(toml::Value::as_array) {
            for member in members {
                let Some(member) = member.as_str() else {
                    graph.complete = false;
                    return graph;
                };
                let pattern = format!(
                    "{}/{}",
                    glob::Pattern::escape(&workspace_root.to_string_lossy().replace('\\', "/")),
                    member
                );
                match glob::glob(&pattern) {
                    Ok(paths) => {
                        for path in paths {
                            match path {
                                Ok(path) => pending.push(path),
                                Err(_) => {
                                    graph.complete = false;
                                    return graph;
                                }
                            }
                        }
                    }
                    Err(_) => {
                        graph.complete = false;
                        return graph;
                    }
                }
            }
        }
        if let Some(dependencies) = workspace
            .get("dependencies")
            .and_then(toml::Value::as_table)
        {
            pending.extend(dependencies.values().filter_map(|specification| {
                specification
                    .get("path")?
                    .as_str()
                    .map(|path| workspace_root.join(path))
            }));
        }
    }
    let mut visited = BTreeSet::new();
    while let Some(directory) = pending.pop() {
        let directory = dunce::canonicalize(&directory).unwrap_or_else(|_| directory.to_path_buf());
        if !visited.insert(directory.clone()) {
            continue;
        }
        let manifest_path = directory.join("Cargo.toml");
        let manifest = cached_cargo_manifest(&manifest_path, manifest_cache, read_manifest);
        if let Some(manifest) = manifest {
            pending.extend(cargo_manifest_path_dependencies(&manifest, &directory));
            if let Some(name) = cargo_manifest_package_name(&manifest)
                && graph.packages.insert(name, directory.clone()).is_some()
            {
                // Distinct manifests cannot establish one unambiguous package identity.
                graph.complete = false;
                return graph;
            }
            graph.manifests.insert(directory.clone(), manifest);
        }
    }
    graph
}

fn cached_cargo_manifest(
    path: &Path,
    cache: &mut BTreeMap<PathBuf, Option<CargoManifestRecord>>,
    read_manifest: &mut impl FnMut(&Path) -> Option<String>,
) -> Option<CargoManifestRecord> {
    if let Some(manifest) = cache.get(path) {
        return manifest.clone();
    }
    let manifest = read_manifest(path).map(CargoManifestRecord::new);
    cache.insert(path.to_path_buf(), manifest.clone());
    manifest
}

fn cargo_manifest_path_dependencies(
    manifest: &CargoManifestRecord,
    package_root: &Path,
) -> BTreeSet<PathBuf> {
    let Some(parsed) = manifest.parsed.as_ref() else {
        return cargo_manifest_dependency_fallback(&manifest.source, package_root);
    };
    let tables = ["dependencies", "dev-dependencies", "build-dependencies"]
        .into_iter()
        .filter_map(|key| parsed.get(key).and_then(toml::Value::as_table));
    let target_tables = parsed
        .get("target")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flat_map(|targets| targets.values())
        .filter_map(toml::Value::as_table)
        .flat_map(|target| {
            ["dependencies", "dev-dependencies", "build-dependencies"]
                .into_iter()
                .filter_map(move |key| target.get(key).and_then(toml::Value::as_table))
        });
    tables
        .chain(target_tables)
        .flat_map(|table| table.values())
        .filter_map(toml::Value::as_table)
        .filter_map(|specification| specification.get("path"))
        .filter_map(toml::Value::as_str)
        .map(|path| package_root.join(path))
        .collect()
}

fn cargo_manifest_package_name(manifest: &CargoManifestRecord) -> Option<String> {
    if let Some(name) = manifest.parsed.as_ref().and_then(|parsed| {
        parsed
            .get("package")?
            .get("name")?
            .as_str()
            .map(str::to_string)
    }) {
        return Some(name);
    }

    // Keep dependency tracking fail-safe when a future Cargo syntax is newer
    // than the bundled TOML parser. Package names are simple quoted scalars,
    // so this narrow fallback can still identify local workspace members.
    let mut in_package = false;
    for raw_line in manifest.source.lines() {
        let line = raw_line.trim();
        if line.starts_with('[') {
            in_package = line == "[package]";
            continue;
        }
        if !in_package {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != "name" {
            continue;
        }
        let value = value.trim();
        return value
            .strip_prefix('"')
            .and_then(|value| value.split_once('"').map(|(name, _)| name.to_string()))
            .or_else(|| {
                value
                    .strip_prefix('\'')
                    .and_then(|value| value.split_once('\'').map(|(name, _)| name.to_string()))
            });
    }
    None
}

fn collect_cargo_package_dependencies(
    package_root: &Path,
    workspace_graph: &CargoWorkspaceGraph,
    visited: &mut BTreeSet<PathBuf>,
    dependencies: &mut BTreeSet<SourceDependencyV1>,
) -> bool {
    let package_root =
        dunce::canonicalize(package_root).unwrap_or_else(|_| package_root.to_path_buf());
    if !visited.insert(package_root.clone()) {
        return true;
    }
    dependencies.insert(SourceDependencyV1::new(&package_root, true));
    let manifest = workspace_graph.manifests.get(&package_root);
    let Some(manifest) = manifest else {
        return false;
    };
    if !workspace_graph.complete {
        return false;
    }
    // Textual discovery can identify candidates, but cannot prove the absence
    // of dependencies in a manifest that failed to parse.
    let Some(parsed) = manifest.parsed.as_ref() else {
        return false;
    };
    let mut dependency_tables = ["dependencies", "dev-dependencies", "build-dependencies"]
        .into_iter()
        .filter_map(|key| parsed.get(key).and_then(toml::Value::as_table))
        .collect::<Vec<_>>();
    if let Some(targets) = parsed.get("target").and_then(toml::Value::as_table) {
        for target in targets.values().filter_map(toml::Value::as_table) {
            dependency_tables.extend(
                ["dependencies", "dev-dependencies", "build-dependencies"]
                    .into_iter()
                    .filter_map(|key| target.get(key).and_then(toml::Value::as_table)),
            );
        }
    }
    for table in dependency_tables {
        for (dependency_name, specification) in table {
            let (specification, dependency_root) = if specification
                .get("workspace")
                .and_then(toml::Value::as_bool)
                == Some(true)
            {
                let inherited = workspace_graph
                    .manifests
                    .get(&workspace_graph.workspace_root)
                    .and_then(|manifest| manifest.parsed.as_ref())
                    .and_then(|root| {
                        root.get("workspace")?
                            .get("dependencies")?
                            .get(dependency_name)
                    });
                let Some(inherited) = inherited else {
                    return false;
                };
                (inherited, &workspace_graph.workspace_root)
            } else {
                (specification, &package_root)
            };
            let local_root = specification
                .get("path")
                .and_then(toml::Value::as_str)
                .map(|path| dependency_root.join(path));
            if let Some(local_root) = local_root
                && !collect_cargo_package_dependencies(
                    &local_root,
                    workspace_graph,
                    visited,
                    dependencies,
                )
            {
                return false;
            }
        }
    }
    true
}

fn cargo_manifest_dependency_fallback(
    manifest: &str,
    package_root: &Path,
) -> BTreeSet<PathBuf> {
    let mut in_dependency_table = false;
    let mut roots = BTreeSet::new();
    for raw_line in manifest.lines() {
        let line = raw_line.trim();
        if line.starts_with('[') && line.ends_with(']') {
            let section = line.trim_matches(['[', ']']).trim();
            in_dependency_table = matches!(
                section,
                "dependencies" | "dev-dependencies" | "build-dependencies"
            ) || section.ends_with(".dependencies")
                || section.ends_with(".dev-dependencies")
                || section.ends_with(".build-dependencies");
            continue;
        }
        if !in_dependency_table || line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((_, specification)) = line.split_once('=') else {
            continue;
        };
        let local_root = inline_dependency_string(specification, "path")
            .map(|path| package_root.join(path));
        if let Some(local_root) = local_root {
            roots.insert(local_root);
        }
    }
    roots
}

fn inline_dependency_string<'a>(specification: &'a str, key: &str) -> Option<&'a str> {
    specification
        .trim()
        .trim_matches(['{', '}'])
        .split(',')
        .filter_map(|field| field.split_once('='))
        .find_map(|(field_key, value)| {
            (field_key.trim() == key).then(|| value.trim().trim_matches(['\'', '"']))
        })
}

fn workspace_cwd_from_arguments(arguments: &serde_json::Value, default_cwd: &Path) -> PathBuf {
    arguments
        .get("workdir")
        .or_else(|| arguments.get("cwd"))
        .and_then(serde_json::Value::as_str)
        .map(PathBuf::from)
        .map(|path| {
            if path.is_absolute() {
                path
            } else {
                default_cwd.join(path)
            }
        })
        .unwrap_or_else(|| default_cwd.to_path_buf())
}

fn command_has_environment_overrides(arguments: &serde_json::Value) -> bool {
    arguments
        .get("env")
        .is_some_and(|env| env.as_object().is_none_or(|entries| !entries.is_empty()))
}

// The second field marks a shell string flattened by the plain-command fast path.
fn dependency_command(arguments: &serde_json::Value) -> Option<(Vec<String>, bool)> {
    if let Some(program) = arguments.get("program").and_then(serde_json::Value::as_str) {
        let mut command = vec![program.to_string()];
        command.extend(
            arguments
                .get("args")
                .and_then(serde_json::Value::as_array)?
                .iter()
                .map(|value| value.as_str().map(str::to_string))
                .collect::<Option<Vec<_>>>()?,
        );
        return Some((command, false));
    }
    for key in ["command", "cmd", "script_body"] {
        match arguments.get(key) {
            Some(serde_json::Value::Array(values)) => {
                return values
                    .iter()
                    .map(|value| value.as_str().map(str::to_string))
                    .collect::<Option<Vec<_>>>()
                    .map(|command| (command, false));
            }
            Some(serde_json::Value::String(command))
                if !command.chars().any(|ch| {
                    matches!(
                        ch,
                        '|' | ';' | '&' | '>' | '<' | '"' | '\'' | '`' | '\n' | '\r'
                    )
                }) =>
            {
                return Some((
                    command.split_whitespace().map(str::to_string).collect(),
                    true,
                ));
            }
            _ => {}
        }
    }
    None
}

fn dependency_search_command(
    arguments: &serde_json::Value,
) -> Option<(Vec<String>, Option<codex_shell_command::shell_detect::ShellType>, bool)> {
    if let Some((command, shell_string)) = dependency_command(arguments) {
        return Some((command, None, shell_string));
    }
    dependency_shell_command(arguments).map(|(command, shell_type)| (command, shell_type, true))
}

fn dependency_shell_command(
    arguments: &serde_json::Value,
) -> Option<(Vec<String>, Option<codex_shell_command::shell_detect::ShellType>)> {
    let script = arguments
        .get("command")
        .or_else(|| arguments.get("cmd"))
        .or_else(|| arguments.get("script_body"))?
        .as_str()?;
    let default_shell = default_user_shell_for_dependencies();
    let shell_type =
        if arguments.get("kind").and_then(serde_json::Value::as_str) == Some("powershell_script") {
            codex_shell_command::shell_detect::ShellType::PowerShell
        } else {
            arguments
                .get("shell")
                .and_then(serde_json::Value::as_str)
                .and_then(shell_type_from_name)
                .unwrap_or(default_shell.shell_type)
        };
    let command = match shell_type {
        codex_shell_command::shell_detect::ShellType::PowerShell => {
            // Keep the host used by execution: `powershell` and `pwsh` have
            // different syntax and separate long-lived AST parser processes.
            let executable = match arguments.get("shell").and_then(serde_json::Value::as_str) {
                Some(shell) => shell.to_string(),
                // The default user shell is the PowerShell lookup itself, so a
                // non-PowerShell default means no PowerShell host is installed.
                None if default_shell.shell_type == codex_shell_command::shell_detect::ShellType::PowerShell => {
                    default_shell.shell_path.to_string_lossy().into_owned()
                }
                None => return None,
            };
            vec![executable, "-Command".to_string(), script.to_string()]
        }
        codex_shell_command::shell_detect::ShellType::Cmd => {
            vec!["cmd".to_string(), "/c".to_string(), script.to_string()]
        }
        codex_shell_command::shell_detect::ShellType::Bash => {
            vec!["bash".to_string(), "-c".to_string(), script.to_string()]
        }
        codex_shell_command::shell_detect::ShellType::Zsh => {
            vec!["zsh".to_string(), "-c".to_string(), script.to_string()]
        }
        codex_shell_command::shell_detect::ShellType::Sh => {
            vec!["sh".to_string(), "-c".to_string(), script.to_string()]
        }
    };
    Some((command, Some(shell_type)))
}

/// Dependency classification runs several times per tool call; resolve the
/// host once instead of repeating the PATH x PATHEXT search each time, as the
/// session does for its own user shell.
fn default_user_shell_for_dependencies() -> &'static codex_shell_command::shell_detect::DetectedShell {
    static DEFAULT_USER_SHELL: std::sync::OnceLock<codex_shell_command::shell_detect::DetectedShell> =
        std::sync::OnceLock::new();
    DEFAULT_USER_SHELL.get_or_init(codex_shell_command::shell_detect::default_user_shell)
}

fn shell_type_from_name(value: &str) -> Option<codex_shell_command::shell_detect::ShellType> {
    let name = command_basename(value);
    match name.as_str() {
        "pwsh" | "powershell" => Some(codex_shell_command::shell_detect::ShellType::PowerShell),
        "cmd" | "cmd.exe" => Some(codex_shell_command::shell_detect::ShellType::Cmd),
        "bash" => Some(codex_shell_command::shell_detect::ShellType::Bash),
        "zsh" => Some(codex_shell_command::shell_detect::ShellType::Zsh),
        "sh" => Some(codex_shell_command::shell_detect::ShellType::Sh),
        _ => None,
    }
}

fn dependencies_for_command(
    command: &[String],
    cwd: &Path,
    source_scope_complete: &mut bool,
) -> BTreeSet<SourceDependencyV1> {
    let Some(program) = command.first().map(|value| command_basename(value)) else {
        return BTreeSet::new();
    };
    if program == "cargo" {
        // Manifest edges omit include_str!/include!, build-script and runtime
        // inputs. Keep their useful paths without certifying complete coverage.
        *source_scope_complete = false;
        return cargo_argv_dependencies(&command[1..], cwd);
    }
    if matches!(program.as_str(), "python" | "python3" | "py" | "just") {
        let runners = crate::validation::repository_runners(cwd);
        if let Some(scope) = runner_source_dependencies(command, cwd, &runners) {
            *source_scope_complete = false;
            return scope;
        }
    }
    let lower = command
        .iter()
        .map(|value| value.to_ascii_lowercase())
        .collect::<Vec<_>>();
    let is_test = (program == "cargo"
        && lower
            .get(1)
            .is_some_and(|arg| arg == "test" || arg == "nextest"))
        || matches!(program.as_str(), "pytest" | "nextest")
        || (matches!(program.as_str(), "python" | "python3" | "py")
            && lower
                .windows(2)
                .any(|args| args == ["-m", "pytest"] || args == ["-m", "unittest"]))
        || (matches!(program.as_str(), "npm" | "pnpm" | "yarn")
            && lower.iter().skip(1).any(|arg| arg == "test"));
    if is_test {
        *source_scope_complete = false;
        // A runner launched in a subdirectory still loads sibling packages and
        // root configuration; scope its result to the enclosing repository.
        let root = codex_git_utils::get_git_repo_root(cwd).unwrap_or_else(|| cwd.to_path_buf());
        return BTreeSet::from([SourceDependencyV1::new(&root, true)]);
    }
    if matches!(
        program.as_str(),
        "cat" | "type" | "get-content" | "gc" | "bat" | "head" | "tail"
    ) {
        return dependencies_for_read_command(&program, command, cwd);
    }
    if program == "grep" {
        return dependencies_for_grep(command, cwd, source_scope_complete);
    }
    if matches!(program.as_str(), "ag" | "fd" | "find") {
        // These programs do not share grep's operand grammar (find can even
        // execute readers). Keep attribution, but do not certify this heuristic.
        *source_scope_complete = false;
    }
    if !matches!(
        program.as_str(),
        "rg" | "ripgrep" | "grep" | "ag" | "fd" | "find"
    ) {
        return BTreeSet::new();
    }

    let files_mode = lower.iter().any(|arg| arg == "--files");
    let mut skipped_pattern = files_mode || matches!(program.as_str(), "fd" | "find");
    let mut option_value = false;
    let mut scopes = Vec::new();
    for arg in command.iter().skip(1) {
        if option_value {
            option_value = false;
            continue;
        }
        if matches!(
            arg.as_str(),
            "-g" | "--glob" | "--iglob" | "-t" | "--type" | "-e" | "--regexp" | "-f" | "--file"
        ) {
            option_value = true;
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        if !skipped_pattern {
            skipped_pattern = true;
            continue;
        }
        scopes.push(arg.clone());
    }
    dependencies_for_search_scopes(scopes, cwd)
}

fn cargo_argv_dependencies(args: &[String], cwd: &Path) -> BTreeSet<SourceDependencyV1> {
    let end = args
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(args.len());
    let args = &args[..end];
    // Do not assign the invocation cwd's graph to a relocated Cargo run.
    if args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "-C" | "--manifest-path" | "--workspace" | "--all" | "--exclude" | "--config"
        ) || arg.starts_with("-C")
            || arg.starts_with("--manifest-path=")
            || arg.starts_with("--exclude=")
            || arg.starts_with("--config=")
    }) {
        return BTreeSet::new();
    }
    let mut packages = BTreeSet::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if matches!(arg.as_str(), "-p" | "--package") {
            index += 1;
            let Some(package) = args.get(index) else {
                return BTreeSet::new();
            };
            packages.insert(package.clone());
        } else if let Some(package) = arg
            .strip_prefix("--package=")
            .or_else(|| arg.strip_prefix("-p"))
        {
            packages.insert(package.to_string());
        }
        index += 1;
    }
    cargo_package_dependencies(packages.iter().map(String::as_str), cwd)
}

fn runner_source_dependencies(
    command: &[String],
    cwd: &Path,
    runners: &[codex_shell_command::validation::RepositoryRunner],
) -> Option<BTreeSet<SourceDependencyV1>> {
    let (program, args) = command.split_first()?;
    let runner = runners
        .iter()
        .find(|runner| runner.matches(program, args))?;
    if let Some(separator) = &runner.passthrough_after {
        let child = &args[args.iter().position(|arg| arg == separator)? + 1..];
        return Some(
            if child
                .first()
                .is_some_and(|program| command_basename(program) == "cargo")
            {
                cargo_argv_dependencies(&child[1..], cwd)
            } else {
                BTreeSet::new()
            },
        );
    }
    if runner.admission_runner.as_deref() == Some("rust_build_status")
        && command_basename(program) == "just"
        && args.first().is_some_and(|arg| arg == "check-lane")
    {
        let (root, _) = runner.path_context.as_ref()?;
        let package = args.get(1)?;
        if package.starts_with('-') {
            return None;
        }
        let mut cargo_args = vec!["check".to_string(), "-p".to_string(), package.clone()];
        cargo_args.extend_from_slice(&args[2..]);
        let mut paths = cargo_argv_dependencies(&cargo_args, &root.join("codex-rs"));
        if !paths.is_empty() {
            paths.insert(SourceDependencyV1::new(&root.join("justfile"), false));
            paths.insert(SourceDependencyV1::new(
                &root.join(".codex/test-runners.json"),
                false,
            ));
            paths.insert(SourceDependencyV1::new(&root.join("scripts/build"), true));
        }
        return Some(paths);
    }
    None
}

fn dependencies_for_grep(
    command: &[String],
    cwd: &Path,
    complete: &mut bool,
) -> BTreeSet<SourceDependencyV1> {
    let mut operands = Vec::new();
    let mut inputs = Vec::new();
    let mut explicit_pattern = false;
    let mut recursive = false;
    let mut options = true;
    let mut args = command.iter().skip(1);
    while let Some(arg) = args.next() {
        if options && arg == "--" {
            options = false;
            continue;
        }
        if options && let Some(long) = arg.strip_prefix("--") {
            let (name, attached) = long
                .split_once('=')
                .map_or((long, None), |(name, value)| (name, Some(value)));
            match name {
                "regexp" | "file" | "exclude-from" | "include" | "exclude" | "exclude-dir"
                | "max-count" | "after-context" | "before-context" | "context" | "binary-files"
                | "directories" | "devices" | "label" | "group-separator" => {
                    let value = attached.or_else(|| args.next().map(String::as_str));
                    match (name, value) {
                        ("regexp", Some(_)) => explicit_pattern = true,
                        ("file", Some(value)) => {
                            explicit_pattern = true;
                            inputs.push(value.to_string());
                        }
                        ("exclude-from", Some(value)) => inputs.push(value.to_string()),
                        ("directories", Some("recurse")) => recursive = true,
                        (_, None) => *complete = false,
                        _ => {}
                    }
                }
                "recursive" => recursive = true,
                "dereference-recursive" => {
                    recursive = true;
                    *complete = false;
                }
                "extended-regexp"
                | "fixed-strings"
                | "basic-regexp"
                | "perl-regexp"
                | "ignore-case"
                | "no-ignore-case"
                | "invert-match"
                | "word-regexp"
                | "line-regexp"
                | "null-data"
                | "no-messages"
                | "quiet"
                | "silent"
                | "byte-offset"
                | "line-number"
                | "with-filename"
                | "no-filename"
                | "only-matching"
                | "text"
                | "count"
                | "files-without-match"
                | "files-with-matches"
                | "null"
                | "initial-tab"
                | "line-buffered"
                | "no-group-separator"
                | "binary"
                | "unix-byte-offsets" => {
                    if attached.is_some() {
                        *complete = false;
                    }
                }
                // Unknown options may consume a pathname or read another input.
                _ => *complete = false,
            }
            continue;
        }
        if options && arg.starts_with('-') && arg != "-" {
            for (offset, flag) in arg[1..].char_indices() {
                match flag {
                    'e' | 'f' | 'm' | 'A' | 'B' | 'C' | 'd' | 'D' => {
                        let rest = &arg[1 + offset + flag.len_utf8()..];
                        let value = if rest.is_empty() {
                            args.next().map(String::as_str)
                        } else {
                            Some(rest)
                        };
                        match (flag, value) {
                            ('e', Some(_)) => explicit_pattern = true,
                            ('f', Some(value)) => {
                                explicit_pattern = true;
                                inputs.push(value.to_string());
                            }
                            ('d', Some("recurse")) => recursive = true,
                            (_, None) => *complete = false,
                            _ => {}
                        }
                        break;
                    }
                    'r' => recursive = true,
                    'R' => {
                        recursive = true;
                        *complete = false;
                    }
                    'E' | 'F' | 'G' | 'P' | 'i' | 'v' | 'w' | 'x' | 'z' | 's' | 'q' | 'b' | 'n'
                    | 'H' | 'h' | 'o' | 'a' | 'I' | 'c' | 'L' | 'l' | 'Z' | 'T' | 'U' | 'u' => {}
                    _ => *complete = false,
                }
            }
            continue;
        }
        operands.push(arg.clone());
    }
    if !explicit_pattern {
        if operands.is_empty() {
            *complete = false;
        } else {
            operands.remove(0);
        }
    }
    if operands.is_empty() {
        if recursive {
            operands.push(".".to_string());
        } else {
            *complete = false;
        }
    }
    let mut dependencies = BTreeSet::new();
    for (input, recursive) in inputs
        .into_iter()
        .map(|path| (path, false))
        .chain(operands.into_iter().map(|path| (path, recursive)))
    {
        if input == "-" {
            *complete = false;
        } else {
            let path = cwd.join(input);
            dependencies.insert(SourceDependencyV1::new(&path, recursive || path.is_dir()));
        }
    }
    dependencies
}
fn dependencies_for_search_scopes(scopes: Vec<String>, cwd: &Path) -> BTreeSet<SourceDependencyV1> {
    if scopes.is_empty() {
        return BTreeSet::from([SourceDependencyV1::new(cwd, true)]);
    }
    scopes
        .into_iter()
        .map(PathBuf::from)
        .map(|path| {
            if path.is_absolute() {
                path
            } else {
                cwd.join(path)
            }
        })
        .map(|path| {
            let recursive = path.is_dir() || path.extension().is_none();
            SourceDependencyV1::new(&path, recursive)
        })
        .collect()
}

fn dependencies_for_read_command(
    program: &str,
    command: &[String],
    cwd: &Path,
) -> BTreeSet<SourceDependencyV1> {
    let mut paths = Vec::new();
    let mut option_value = false;
    for arg in command.iter().skip(1) {
        let lower = arg.to_ascii_lowercase();
        if option_value {
            option_value = false;
            continue;
        }
        if matches!(program, "get-content" | "gc") {
            if matches!(lower.as_str(), "-path" | "-literalpath") {
                option_value = false;
                continue;
            }
            if matches!(
                lower.as_str(),
                "-totalcount"
                    | "-tail"
                    | "-readcount"
                    | "-encoding"
                    | "-filter"
                    | "-include"
                    | "-exclude"
                    | "-stream"
            ) {
                option_value = true;
                continue;
            }
            if matches!(lower.as_str(), "-raw" | "-force" | "-wait") {
                continue;
            }
        } else if matches!(program, "head" | "tail")
            && matches!(lower.as_str(), "-n" | "--lines" | "-c" | "--bytes")
        {
            option_value = true;
            continue;
        }
        if arg.starts_with(['-', '~']) || arg.contains(['*', '?', '[', ']']) {
            return BTreeSet::new();
        }
        paths.push(arg.as_str());
    }
    if paths.is_empty() {
        return BTreeSet::new();
    }
    paths
        .into_iter()
        .map(PathBuf::from)
        .map(|path| {
            if path.is_absolute() {
                path
            } else {
                cwd.join(path)
            }
        })
        .map(|path| SourceDependencyV1::new(&path, false))
        .collect()
}

enum PlainCommandDependencies {
    /// A pipeline stage or host query that reads no workspace files itself.
    Transparent,
    Scoped(BTreeSet<SourceDependencyV1>),
    /// The command may read anywhere; the whole batch stays opaque.
    Unknown,
}

fn plain_command_source_dependencies(
    commands: &[Vec<String>],
    index: usize,
    shell_type: Option<codex_shell_command::shell_detect::ShellType>,
    cwd: &Path,
    source_scope_complete: &mut bool,
) -> PlainCommandDependencies {
    let command = &commands[index];
    let Some(program) = command.first().map(|value| command_basename(value)) else {
        return PlainCommandDependencies::Unknown;
    };
    let arguments = &command[1..];
    let powershell = matches!(shell_type, Some(codex_shell_command::shell_detect::ShellType::PowerShell));
    if matches!(program.as_str(), "rg" | "rga" | "ripgrep") {
        return match codex_command_analysis::command_search::rg_search_dependency_paths(
            command, cwd,
        ) {
            Some(dependencies) => {
                *source_scope_complete &= dependencies.is_complete();
                PlainCommandDependencies::Scoped(
                    dependencies
                        .paths
                        .into_iter()
                        .map(|path| {
                            let recursive = path.is_dir() || path.extension().is_none();
                            SourceDependencyV1::new(&path, recursive)
                        })
                        .collect(),
                )
            }
            // `rg --version` and other non-search invocations read nothing.
            None => PlainCommandDependencies::Transparent,
        };
    }
    if is_transparent_pipeline_stage(&program, arguments, powershell)
        || is_host_query_command(&program)
    {
        return if arguments_mention_workspace_reader(arguments) {
            PlainCommandDependencies::Unknown
        } else {
            PlainCommandDependencies::Transparent
        };
    }
    match program.as_str() {
        "head" | "tail" if read_command_only_stdin(&program, arguments) => {
            PlainCommandDependencies::Transparent
        }
        "get-childitem" | "gci" => directory_listing_dependencies(arguments, true, cwd),
        "ls" | "dir" => directory_listing_dependencies(arguments, powershell, cwd),
        "get-item" | "gi" | "test-path" if powershell => literal_path_dependencies(
            powershell_path_operands(arguments, &[], /*positional_pattern*/ false),
            cwd,
        )
        .unwrap_or(PlainCommandDependencies::Unknown),
        "select-string" | "sls" if powershell => literal_path_dependencies(
            powershell_path_operands(arguments, &["-pattern"], /*positional_pattern*/ true),
            cwd,
        )
        // Without a path the cmdlet filters its pipeline input.
        .unwrap_or(PlainCommandDependencies::Transparent),
        "git" if codex_command_analysis::command_mutation::command_is_read_only_git(command) => {
            // Read-only is not necessarily local: remote refs cannot be
            // certified by any worktree or Git-directory watch.
            if command.iter().any(|arg| arg == "ls-remote") {
                return PlainCommandDependencies::Unknown;
            }
            let Some(root) = codex_git_utils::get_git_repo_root(cwd).and_then(|root| {
                codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path(root).ok()
            }) else {
                return PlainCommandDependencies::Unknown;
            };
            let Some((git_dir, common_dir, _)) = crate::workspace::resolve_git_dirs(&root)
            else {
                return PlainCommandDependencies::Unknown;
            };
            // A command launched below the root can observe siblings. Git's
            // metadata events deliberately do not stale recursive worktree
            // watches, so retain explicit watches for linked worktrees too.
            PlainCommandDependencies::Scoped(BTreeSet::from([
                SourceDependencyV1::new(root.as_path(), true),
                SourceDependencyV1::new(root.join(".git").as_path(), true),
                SourceDependencyV1::new(&git_dir, true),
                SourceDependencyV1::new(&common_dir, true),
            ]))
        }
        _ => {
            let dependencies = dependencies_for_command(command, cwd, source_scope_complete);
            if dependencies.is_empty() {
                PlainCommandDependencies::Unknown
            } else {
                PlainCommandDependencies::Scoped(dependencies)
            }
        }
    }
}

fn is_transparent_pipeline_stage(program: &str, arguments: &[String], powershell: bool) -> bool {
    if powershell
        && matches!(
            program,
            "select-object"
                | "select"
                | "where-object"
                | "where"
                | "?"
                | "sort-object"
                | "sort"
                | "measure-object"
                | "measure"
                | "format-table"
                | "ft"
                | "format-list"
                | "fl"
                | "format-wide"
                | "fw"
                | "format-custom"
                | "fc"
                | "out-string"
                | "out-null"
                | "out-default"
                | "out-host"
                | "group-object"
                | "group"
                | "get-unique"
                | "gu"
                | "foreach-object"
                | "foreach"
                | "%"
                | "write-output"
                | "write"
                | "echo"
                | "write-host"
                | "write-verbose"
                | "write-information"
                | "write-warning"
                | "write-error"
                | "convertto-json"
                | "convertfrom-json"
                | "convertto-csv"
                | "set-strictmode"
        )
    {
        return true;
    }
    // POSIX filters read a file only when given an operand; `tr`, `echo`, and
    // `printf` never do.
    matches!(program, "tr" | "echo" | "printf" | "true" | "false")
        || (matches!(program, "sort" | "uniq" | "wc" | "cut" | "nl" | "column")
            && read_command_only_stdin(program, arguments))
}

fn is_host_query_command(program: &str) -> bool {
    matches!(
        program,
        "get-ciminstance"
            | "get-wmiobject"
            | "get-process"
            | "gps"
            | "get-date"
            | "get-location"
            | "gl"
            | "pwd"
            | "hostname"
            | "whoami"
            | "get-host"
            | "get-command"
            | "gcm"
            | "get-service"
            | "get-psdrive"
            | "get-module"
            | "get-alias"
            | "gal"
            | "get-variable"
            | "gv"
            | "start-sleep"
            | "sleep"
            | "date"
            | "uname"
            | "id"
            | "printenv"
    )
}

/// Parsed argv holds literal words only, but keep script-block style
/// arguments that name a reader opaque rather than transparent.
fn arguments_mention_workspace_reader(arguments: &[String]) -> bool {
    arguments.iter().any(|argument| {
        let lower = argument.to_ascii_lowercase();
        lower.contains('{')
            || [
                "get-content",
                "get-childitem",
                "get-item",
                "select-string",
                "import-csv",
                "test-path",
                "[io.file]",
                "readall",
            ]
            .iter()
            .any(|reader| lower.contains(reader))
    })
}

// Certify transparent stdin use only when the grammar is known. Any path
// or unsupported switch falls through to the conservative classifier.
fn read_command_only_stdin(program: &str, arguments: &[String]) -> bool {
    let mut options = true;
    let mut input_or_output = 0;
    let mut args = arguments.iter();
    while let Some(argument) = args.next() {
        if options && argument == "--" {
            options = false;
        } else if argument == "-" {
            input_or_output += 1;
            if matches!(program, "uniq") && input_or_output > 1 {
                return false;
            }
        } else if !options || !argument.starts_with('-') {
            return false;
        } else {
            match program {
                "wc" if matches!(argument.as_str(), "-c" | "-l" | "-m" | "-w" | "-L" |
                    "--bytes" | "--lines" | "--chars" | "--words" | "--max-line-length") => {}
                "sort" if matches!(argument.as_str(), "-n" | "-r" | "-u" | "--numeric-sort" |
                    "--reverse" | "--unique") => {}
                "head" | "tail" => {
                    if matches!(argument.as_str(), "-n" | "--lines" | "-c" | "--bytes") {
                        if !args.next().is_some_and(|value| value.trim_start_matches(['+', '-'])
                            .bytes().next().is_some_and(|byte| byte.is_ascii_digit())) {
                            return false;
                        }
                    } else if !argument.strip_prefix('-').is_some_and(|value|
                        value.as_bytes().first().is_some_and(u8::is_ascii_digit)
                        && value.bytes().all(|byte| byte.is_ascii_digit()))
                    {
                        return false;
                    }
                }
                _ => return false,
            }
        }
    }
    true
}

fn directory_listing_dependencies(
    arguments: &[String],
    powershell: bool,
    cwd: &Path,
) -> PlainCommandDependencies {
    let paths = if powershell {
        let Some(paths) = powershell_path_operands(
            arguments,
            &["-filter", "-include", "-exclude", "-depth", "-attributes"],
            /*positional_pattern*/ false,
        ) else {
            return PlainCommandDependencies::Unknown;
        };
        paths
    } else {
        arguments
            .iter()
            .filter(|argument| !argument.starts_with('-'))
            .cloned()
            .collect()
    };
    if paths.is_empty() {
        // A listing depends on the entries of the listed directory, so it is
        // recorded recursively even without `-Recurse`.
        return PlainCommandDependencies::Scoped(BTreeSet::from([SourceDependencyV1::new(
            cwd, true,
        )]));
    }
    literal_path_dependencies(Some(paths), cwd)
        .map(|dependencies| match dependencies {
            PlainCommandDependencies::Scoped(scoped) => PlainCommandDependencies::Scoped(
                scoped
                    .into_iter()
                    .map(|dependency| SourceDependencyV1 {
                        recursive: true,
                        ..dependency
                    })
                    .collect(),
            ),
            other => other,
        })
        .unwrap_or(PlainCommandDependencies::Unknown)
}

/// Returns the literal path operands of a PowerShell cmdlet, or `None` when an
/// operand is a wildcard or another dynamic form the parser cannot scope.
fn powershell_path_operands(
    arguments: &[String],
    value_parameters: &[&str],
    positional_pattern: bool,
) -> Option<Vec<String>> {
    const COMMON_VALUE_PARAMETERS: &[&str] = &[
        "-erroraction",
        "-ea",
        "-warningaction",
        "-wa",
        "-informationaction",
        "-ia",
        "-errorvariable",
        "-ev",
        "-warningvariable",
        "-wv",
        "-informationvariable",
        "-iv",
        "-outvariable",
        "-ov",
        "-outbuffer",
        "-ob",
        "-pipelinevariable",
        "-pv",
        "-pathtype",
        "-encoding",
        "-credential",
        "-stream",
        "-context",
        "-culture",
    ];
    let mut paths = Vec::new();
    let mut expecting = None::<bool>;
    // Named parameters bind before positional arguments, even when they occur
    // after the path. Only skip a positional pattern when none was named.
    let mut positional_skipped = arguments
        .iter()
        .any(|argument| argument.eq_ignore_ascii_case("-pattern"));
    for argument in arguments {
        if let Some(is_path) = expecting.take() {
            if is_path {
                paths.push(argument.clone());
            } else if argument.starts_with('-') {
                // A flag following a value parameter means the value was omitted.
                return None;
            }
            continue;
        }
        let lower = argument.to_ascii_lowercase();
        if argument.starts_with('-') && !argument.starts_with("--") {
            if matches!(lower.as_str(), "-path" | "-literalpath" | "-lp") {
                expecting = Some(true);
            } else if value_parameters.contains(&lower.as_str())
                || COMMON_VALUE_PARAMETERS.contains(&lower.as_str())
            {
                expecting = Some(false);
            }
            continue;
        }
        if positional_pattern && !positional_skipped {
            // `Select-String pattern path...`: the first positional operand is the pattern.
            positional_skipped = true;
            continue;
        }
        paths.push(argument.clone());
    }
    if expecting.is_some() {
        return None;
    }
    Some(paths)
}

/// Scopes literal path operands as non-recursive dependencies. Returns `None`
/// when there are no operands and `Some(Unknown)` for wildcard or dynamic forms.
fn literal_path_dependencies(
    paths: Option<Vec<String>>,
    cwd: &Path,
) -> Option<PlainCommandDependencies> {
    let paths = paths?;
    if paths.is_empty() {
        return None;
    }
    if paths
        .iter()
        .any(|path| path.starts_with(['~', '$']) || path.contains(['*', '?', '[', ']', ',']))
    {
        return Some(PlainCommandDependencies::Unknown);
    }
    Some(PlainCommandDependencies::Scoped(
        paths
            .into_iter()
            .map(PathBuf::from)
            .map(|path| {
                if path.is_absolute() {
                    path
                } else {
                    cwd.join(path)
                }
            })
            .map(|path| SourceDependencyV1::new(&path, false))
            .collect(),
    ))
}

fn command_basename(value: &str) -> String {
    Path::new(value)
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or(value)
        .to_ascii_lowercase()
}

pub fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

