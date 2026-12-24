//! Journal mutation application and provider consumption accounting.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::PathBuf;

use codex_protocol::models::FunctionCallOutputBody;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_protocol::models::ResponseItem;
use serde::Deserialize;
use serde::Serialize;

use crate::workspace::WorkspaceEvidenceIdentity;

use super::ArtifactOrigin;
use super::ExposedRepresentation;
use super::ModelGenerationId;
use super::NestedWorkspaceEvidence;
use super::RecoveredArtifactCoverage;
use super::RetiredFailurePin;
use super::SourceInspectionOrigin;
use super::ToolHistoryCandidate;
use super::ToolHistoryState;
use super::WorkspaceEvidenceObservation;
use super::canonical_model_visible_output_text;
use super::read_evidence::merge_recovered_selectors;
use super::retention::DirectoryKind;
use super::retention::interrupted_input_members;
use super::sha256;
use super::textual_output_body;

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
    pub fn context_source_directory(
        source: &str,
        artifact_id: &str,
        items: &serde_json::Value,
    ) -> Option<Self> {
        let members = match DirectoryKind::for_source(source)? {
            DirectoryKind::Pins => items.as_array()?.iter()
                .filter_map(|pin| pin["artifact_id"].as_str().map(str::to_owned))
                .collect(),
            DirectoryKind::InterruptedInput => interrupted_input_members(&items["additional_context"]),
        };
        Some(Self::RegisterArtifactDirectory { artifact_id: artifact_id.to_owned(), members })
    }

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
                        DirectoryKind::for_origin(source).is_some()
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

impl ToolHistoryState {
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
}
