//! Find artifact references and render the exact recovery sidecar for compaction.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::collections::BTreeSet;

use codex_protocol::models::ResponseItem;

use super::ArtifactOrigin;
use super::ToolHistoryCandidate;
use super::ToolHistoryState;
use super::WorkspaceEvidenceObservation;
use super::canonical_textual_output_identity;
use super::receipts::json_object_matches_artifact_reference;
use super::sha256;

const ARTIFACT_PINS_HELP: &str =
    "Follow each reference_check and its recovery route; unavailable or mismatched references are not usable evidence. Checks are point-in-time and deliver no content. Recovered selectors record historical delivery, not semantic examination. Use read_tool_output with original selectors only when needed; preserve continuations and never replay producers to recover output.";
const ARTIFACT_DIRECTORY_ORIGIN: &str = "context:artifact_directory";

pub const COMPACTION_ARTIFACT_PIN_TOKEN_BUDGET: usize = 2_000;
const COMPACTION_ARTIFACT_PIN_MAX_ITEMS: usize = 32;

#[derive(Default)]
pub(super) struct ArtifactReferenceScan {
    pub(super) candidate_positions: BTreeMap<String, (std::cmp::Reverse<usize>, usize)>,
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

type ReverseSourceObservations<'a> = BTreeMap<&'a str, Vec<&'a WorkspaceEvidenceObservation>>;

impl ToolHistoryState {
    /// Match literal substrings, including overlapping or arbitrary legacy handles.
    /// Canonical artifact IDs have the UUID display shape, so they can all be
    /// found in one scan without a per-artifact traversal of the history.
    pub(super) fn internal_artifact_references<'a>(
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

    pub(super) fn scan_artifact_references(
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
            if call_id != ARTIFACT_DIRECTORY_ORIGIN {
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
            "instruction": ARTIFACT_PINS_HELP,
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
}

fn visit_artifact_reference_objects(
    value: &serde_json::Value,
    visit: &mut impl FnMut(&serde_json::Value, &serde_json::Map<String, serde_json::Value>),
) {
    match value {
        serde_json::Value::String(text) => {
            let text = super::phase_checkpoint::phase_checkpoint_body(text).unwrap_or(text);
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
