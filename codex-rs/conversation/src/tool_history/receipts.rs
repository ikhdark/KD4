//! Render bounded receipts and authenticate recorded tool and tool-search outputs.

mod delivery;
mod tool_search;

use std::sync::Arc;

use codex_protocol::models::ResponseItem;
use codex_utils_output_truncation::approx_token_count;
use codex_utils_output_truncation::truncate_text_to_token_ceiling;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;

use super::ToolHistoryCandidate;
use super::ToolHistoryCandidateDerived;
use super::read_evidence::ReadEvidenceView;
use super::read_evidence::insert_selector_evidence;
use super::read_evidence::read_evidence_fields;
use super::read_evidence::selected_parts;
use super::read_evidence::selector_succeeded;
use super::default_true;
use super::is_sha256_hex;
use super::sha256;
use super::textual_output_identity;
pub use delivery::MODEL_DELIVERY_UNAVAILABLE_PREFIX;
pub use delivery::UNAVAILABLE_MODEL_PROJECTION;
pub use delivery::is_model_delivery_unavailable_receipt;
pub use delivery::is_unavailable_tool_result;
pub use tool_search::TOOL_SEARCH_RECEIPT_VERSION;
pub use tool_search::ToolSearchReceiptV1;
pub use tool_search::tool_search_receipt_id;

const SELECTOR_HELP: &str =
    "search lines bytes section json_pointer; continuation or child_selectors";
const STALE_SNAPSHOT: &str =
    "STALE: historical snapshot only; revalidate before using as current evidence.";

const RECEIPT_VERSION: u8 = 2;
const LEGACY_RECEIPT_VERSION: u8 = 1;
const RECEIPT_MAX_TOKENS: usize = 256;
const RECEIPT_DIGEST_TARGET_TOKENS: usize = 96;
/// A checkpoint pin stays in every later request, so it quotes only enough to
/// tell which output it stands for.
const CHECKPOINT_PIN_DIGEST_BYTES: usize = 160;
const ARTIFACT_PIN_KIND: &str = "tool_history_artifact_pin";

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
pub(super) enum ToolHistoryReceipt {
    V2(ToolHistoryReceiptV2),
    V1(ToolHistoryReceiptV1),
}

impl ToolHistoryReceipt {
    pub(super) fn receipt_id(&self) -> &str {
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

/// Checkpoint pins name only the artifact and its size. The fuller pins of the
/// compaction sidecar and of older builds also carry a version and a hash.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct ToolHistoryArtifactPin {
    version: Option<u8>,
    kind: String,
    artifact_id: String,
    bytes: u64,
    sha256: Option<String>,
}

impl ToolHistoryCandidate {
    pub(super) fn artifact_pin_value(&self) -> Option<serde_json::Value> {
        if !self.artifact_pin_available() {
            return None;
        }
        let value = serde_json::from_str::<serde_json::Value>(self.bounded_model_output.as_str()).ok();
        Some(serde_json::json!({
            "version": 1,
            "kind": ARTIFACT_PIN_KIND,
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
                "instruction": SELECTOR_HELP
            }
        }))
    }

    /// What a retired output leaves in the prompt. The artifact ID alone recovers
    /// it, the artifact store holds the hash, and the index of the trim says once
    /// how to read it.
    pub(super) fn checkpoint_pin_value(&self) -> Option<serde_json::Value> {
        if !self.artifact_pin_available() {
            return None;
        }
        let value = serde_json::from_str::<serde_json::Value>(self.bounded_model_output.as_str()).ok();
        let digest = self.receipt_digest_input(value.as_ref());
        let end = digest.floor_char_boundary(CHECKPOINT_PIN_DIGEST_BYTES);
        let mut pin = serde_json::json!({
            "kind": ARTIFACT_PIN_KIND,
            "artifact_id": self.artifact_id,
            "bytes": self.artifact_bytes,
            "digest": digest[..end].trim_end(),
        });
        if !self.successful {
            pin["successful"] = false.into();
        }
        if let Some(evidence) = self.receipt_evidence(value.as_ref()) {
            pin["evidence"] = evidence;
        }
        Some(pin)
    }

    pub(super) fn artifact_pin_available(&self) -> bool {
        self.complete && self.projection_eligible
    }

    pub(super) fn refresh_derived(&mut self) {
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

    pub(super) fn refresh_receipt_after_source_invalidation(&mut self) {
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
                    "{STALE_SNAPSHOT} {}",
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
                    | "write_stdin"
            )
        ) {
            return None;
        }
        let value = value?;
        let is_read = matches!(
            self.tool_identity.rsplit('.').next(),
            Some("read_file" | "read_tool_output")
        );
        let mut fields = if is_read {
            read_evidence_fields(value, ReadEvidenceView::Receipt)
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
        if !is_read {
            insert_selector_evidence(&mut fields, value, ReadEvidenceView::Receipt);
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
                if result.get("status").is_some() && !selector_succeeded(result) {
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
                && let Some(text) = selected_parts(value)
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
            Some("exec_command" | "write_stdin" | "exec" | "wait")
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

// Serde's `skip_serializing_if` callback contract passes the field by reference.
#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_true(value: &bool) -> bool {
    *value
}

pub(super) fn json_object_matches_artifact_reference(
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
        .is_some_and(|kind| kind == ARTIFACT_PIN_KIND)
        && ToolHistoryArtifactPin::deserialize(value).is_ok_and(|pin| {
            pin.version.is_none_or(|version| version == 1)
                && pin.artifact_id == candidate.artifact_id
                && pin.bytes == candidate.artifact_bytes
                && pin.sha256.is_none_or(|sha256| sha256 == candidate.artifact_sha256)
        })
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
