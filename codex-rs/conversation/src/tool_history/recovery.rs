//! Recover artifact provenance, delivery coverage and exact source inspection evidence.

use std::collections::BTreeMap;

use codex_protocol::models::ResponseItem;

use super::ArtifactOrigin;
use super::EvidenceAttribution;
use super::RecoveredArtifactCoverage;
use super::SourceInspectionOrigin;
use super::ToolHistoryState;
use super::canonical_textual_output_identity;
use super::checkpoint_pins::FailureResolutionIndex;
use super::phase_checkpoint_ids;
use super::read_evidence::FORGOTTEN_COVERAGE;
use super::read_evidence::recovered_byte_range;

const HISTORY_COVERAGE_MEANING: &str =
    "canonical history and historical acquisition only; current model visibility and necessity remain unknown";
pub const CHILD_REPORT_ORIGIN_PREFIX: &str = "context:child_report:";

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum ReportRetrieval {
    Complete,
    Unknown,
    NotRecorded,
    Partial,
}

impl ToolHistoryState {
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
            "reference_status":EvidenceAttribution::from_recorded(identity.is_some()).as_str(),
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
        evidence["availability_scope"] = HISTORY_COVERAGE_MEANING.into();
        evidence
    }

    /// Native content acquisition is observable; semantic review/integration is
    /// not. Reuse immutable origins and the persisted recovery-range ledger.
    pub fn child_report_retrieval(&self) -> Vec<serde_json::Value> {
        self.internal_artifact_origins.iter().filter_map(|(id, origin)| {
            let report = origin.0.strip_prefix(CHILD_REPORT_ORIGIN_PREFIX)?;
            let mut parts = report.rsplitn(3, ':');
            let handoff = parts.next()?;
            let thread = parts.next()?;
            let path = parts.next()?;
            let selectors = self.recovered_artifact_selectors(id).unwrap_or_default();
            let complete = selectors.iter().any(|selector| {
                recovered_byte_range(selector) == Some((0, origin.1))
                    || (selector["kind"] == "json_pointer" && selector["pointer"] == ""
                        && selector["semantic_value"] == true)
            });
            let retrieval = if complete {
                ReportRetrieval::Complete
            } else if selectors.iter().any(|selector| selector["kind"] == FORGOTTEN_COVERAGE) {
                ReportRetrieval::Unknown
            } else if selectors.is_empty() {
                ReportRetrieval::NotRecorded
            } else {
                ReportRetrieval::Partial
            };
            Some(serde_json::json!({
                "agent_path": path, "source_thread_id": thread,
                "handoff": handoff, "full_report_retrieval": retrieval,
                "integration": "not_established_by_retrieval",
                "recovery": codex_tool_artifacts::byte_recovery_recipe(id, origin.1),
                "canonical_bytes":origin.1, "canonical_sha256":origin.2,
            }))
        }).collect()
    }

    pub(super) fn recovered_artifact_selectors(&self, id: &str) -> Option<&[serde_json::Value]> {
        let coverage = self.recovered_artifacts.get(id)?;
        (self.artifact_identity(id) == Some((coverage.bytes, coverage.sha256.as_str())))
            .then_some(coverage.selectors.as_slice())
    }

    pub(super) fn prune_recovered_artifacts(&mut self) {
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
            coverage.source_inspection_selectors.iter()
                .filter_map(recovered_byte_range)
                .filter(|&(_, end)| end <= bytes)
                .collect::<Vec<_>>()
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
}
