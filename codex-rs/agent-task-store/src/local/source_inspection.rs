//! Applicability of already captured native source evidence. Freshness checks
//! never create acquisition records or establish semantic correctness.

use super::effective_criteria;
use crate::{AgentStatusClaim, Assignment, Attempt, CriterionAssessment, CriterionEvidenceKind,
    CriterionEvidenceRequirement, CriterionResult, CriterionStatus, EvidenceFreshness,
    SourceInspectionResult, StoreError, StoreResult, ValidationCall};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;

// Match the native producer's bound. Unknown, unreadable, changed and oversized
// targets fail closed; checking a hash never delivers source or acquires it.
const MAX_SOURCE_BYTES: u64 = 8 * 1024 * 1024;

/// Rows ONE validation operation has read inside its single transaction: one
/// DAG authority observation or one proof batch. That operation creates it and
/// drops it; it is never carried into a retry, a later poll or another
/// transaction. File contents are not rows: every assessment hashes them again.
#[derive(Default)]
pub(super) struct SourceObservation {
    // Keyed by the statement's exact bindings.
    roots: BTreeMap<String, Option<String>>,
    calls: BTreeMap<(String, String, String), Arc<Vec<ValidationCall>>>,
}

async fn current_fingerprint(root: PathBuf, path: String) -> Option<(String, u64)> {
    tokio::task::spawn_blocking(move || {
        let root = std::fs::canonicalize(root).ok()?;
        let target = root.join(path);
        let canonical = std::fs::canonicalize(&target).ok()?;
        if !canonical.starts_with(&root) { return None; }
        let (mut file, before) = codex_file_system::open_confined_file_with_metadata(&root, &canonical).ok()?;
        if !before.is_file() || before.len() > MAX_SOURCE_BYTES { return None; }
        let file_id = codex_file_system::file_identity(&file).ok()?;
        let mut digest = Sha256::new();
        let mut bytes = 0_u64;
        let mut buffer = [0_u8; 64 * 1024];
        loop {
            let count = file.read(&mut buffer).ok()?;
            if count == 0 { break; }
            bytes = bytes.checked_add(count as u64)?;
            if bytes > MAX_SOURCE_BYTES { return None; }
            digest.update(&buffer[..count]);
        }
        let after = file.metadata().ok()?;
        let (named_file, named) = codex_file_system::open_confined_file_with_metadata(&root, &target).ok()?;
        if codex_file_system::file_identity(&named_file).ok()? != file_id
            || bytes != before.len() || bytes != after.len()
            || before.modified().ok()? != after.modified().ok()?
            || named.len() != after.len() || named.modified().ok()? != after.modified().ok()?
            || std::fs::canonicalize(&target).ok()? != canonical
        {
            return None;
        }
        Some((hex::encode(digest.finalize()), bytes))
    }).await.ok().flatten()
}

pub(super) async fn assess_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment: &Assignment,
    attempt: &Attempt,
    results: &[CriterionResult],
    cited_call_ids: &[String],
    allow_uncited: bool,
) -> StoreResult<Vec<CriterionAssessment>> {
    assess_tx_with_freshness(transaction, assignment, attempt, results, cited_call_ids, allow_uncited)
        .await.map(|(assessments, _)| assessments)
}

// A successful live check must still wake on change. Conversely, a missing
// citation in a sealed receipt cannot be restored by changing the filesystem.
#[derive(Default)]
pub(super) struct EvidenceObservation {
    pub(super) live: bool,
    pub(super) fixed_gap: bool,
}

pub(super) async fn assess_tx_with_freshness(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment: &Assignment,
    attempt: &Attempt,
    results: &[CriterionResult],
    cited_call_ids: &[String],
    allow_uncited: bool,
) -> StoreResult<(Vec<CriterionAssessment>, EvidenceObservation)> {
    assess_selected_observed_tx(
        transaction, assignment, attempt, results, cited_call_ids, allow_uncited, None, None,
    ).await
}

pub(super) async fn assess_selected_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment: &Assignment,
    attempt: &Attempt,
    results: &[CriterionResult],
    cited_call_ids: &[String],
    allow_uncited: bool,
    selected: Option<&[String]>,
) -> StoreResult<(Vec<CriterionAssessment>, bool)> {
    assess_selected_observed_tx(
        transaction, assignment, attempt, results, cited_call_ids, allow_uncited, selected, None,
    ).await.map(|(assessed, observation)| (assessed, observation.live))
}

/// `assess_tx_with_freshness` for one assessment of a larger operation.
pub(super) async fn assess_observed_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment: &Assignment,
    attempt: &Attempt,
    results: &[CriterionResult],
    cited_call_ids: &[String],
    allow_uncited: bool,
    observation: &mut SourceObservation,
) -> StoreResult<(Vec<CriterionAssessment>, EvidenceObservation)> {
    assess_selected_observed_tx(
        transaction, assignment, attempt, results, cited_call_ids, allow_uncited, None,
        Some(observation),
    ).await
}

#[allow(clippy::too_many_arguments)]
async fn assess_selected_observed_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment: &Assignment,
    attempt: &Attempt,
    results: &[CriterionResult],
    cited_call_ids: &[String],
    allow_uncited: bool,
    selected: Option<&[String]>,
    mut observation: Option<&mut SourceObservation>,
) -> StoreResult<(Vec<CriterionAssessment>, EvidenceObservation)> {
    let mut cited = Vec::new();
    let mut uncited = std::collections::BTreeSet::<&String>::new();
    let mut has_policies = false;
    let criteria = effective_criteria(assignment, attempt.amendment.as_ref());
    for criterion in criteria.iter() {
        if selected.is_some_and(|ids| !ids.contains(&criterion.id)) {
            continue;
        }
        let policy = &criterion.evidence_policy;
        if policy.kind == CriterionEvidenceRequirement::ReportOnly {
            continue;
        }
        has_policies = true;
        if let Some(reference) = results.iter().find(|result| result.criterion_id == criterion.id)
            .and_then(|result| result.evidence_ref.as_ref())
        {
            cited.push(&reference.call_id);
        } else if allow_uncited {
            uncited.extend(assignment.required_evidence.iter()
                .filter(|required| policy.matches_summary(required)));
        }
    }
    if !has_policies { return Ok((Vec::new(), EvidenceObservation::default())); }
    let calls = if cited.is_empty() && uncited.is_empty() {
        Arc::default()
    } else {
        let key = (attempt.attempt_id.to_string(), super::encode(&cited)?, super::encode(&uncited)?);
        match observation.as_deref().and_then(|observation| observation.calls.get(&key)) {
            Some(calls) => calls.clone(),
            None => {
                let calls = Arc::new(sqlx::query_scalar::<_, String>(
                    "SELECT body_json FROM validation_calls WHERE attempt_id = ?
                     AND (call_id IN (SELECT value FROM json_each(?))
                       OR json_extract(body_json, '$.command_summary') IN (SELECT value FROM json_each(?)))
                     ORDER BY julianday(json_extract(recorded_at, '$')), call_id",
                ).bind(key.0.as_str()).bind(key.1.as_str())
                 .bind(key.2.as_str()).fetch_all(&mut **transaction).await?
                 .into_iter().map(|body| super::decode::<ValidationCall>(&body)).collect::<StoreResult<Vec<_>>>()?);
                if let Some(observation) = observation.as_deref_mut() {
                    observation.calls.insert(key, calls.clone());
                }
                calls
            }
        }
    };
    assess_selected_with_calls_tx(
        transaction, assignment, attempt, results, cited_call_ids, allow_uncited, &calls, selected,
        observation,
    ).await
}

/// Reuse records loaded in the caller's transaction without caching applicability.
pub(super) async fn assess_with_calls_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment: &Assignment,
    attempt: &Attempt,
    results: &[CriterionResult],
    cited_call_ids: &[String],
    allow_uncited: bool,
    calls: &[ValidationCall],
) -> StoreResult<(Vec<CriterionAssessment>, EvidenceObservation)> {
    assess_selected_with_calls_tx(
        transaction, assignment, attempt, results, cited_call_ids, allow_uncited, calls, None, None,
    ).await
}

/// `assess_with_calls_tx` for one assessment of a larger operation.
#[allow(clippy::too_many_arguments)]
pub(super) async fn assess_with_calls_observed_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment: &Assignment,
    attempt: &Attempt,
    results: &[CriterionResult],
    cited_call_ids: &[String],
    allow_uncited: bool,
    calls: &[ValidationCall],
    observation: &mut SourceObservation,
) -> StoreResult<(Vec<CriterionAssessment>, EvidenceObservation)> {
    assess_selected_with_calls_tx(
        transaction, assignment, attempt, results, cited_call_ids, allow_uncited, calls, None,
        Some(observation),
    ).await
}

#[allow(clippy::too_many_arguments)]
async fn assess_selected_with_calls_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment: &Assignment,
    attempt: &Attempt,
    results: &[CriterionResult],
    cited_call_ids: &[String],
    allow_uncited: bool,
    calls: &[ValidationCall],
    selected: Option<&[String]>,
    observation: Option<&mut SourceObservation>,
) -> StoreResult<(Vec<CriterionAssessment>, EvidenceObservation)> {
    let effective = effective_criteria(assignment, attempt.amendment.as_ref());
    let criteria = effective.iter()
        .filter(|criterion| selected.is_none_or(|ids| ids.contains(&criterion.id))
            && criterion.evidence_policy.kind != CriterionEvidenceRequirement::ReportOnly)
        .collect::<Vec<_>>();
    if criteria.is_empty() { return Ok((Vec::new(), EvidenceObservation::default())); }
    let root = if criteria.iter().any(|criterion| {
        let policy = &criterion.evidence_policy;
        policy.kind == CriterionEvidenceRequirement::SourceInspection
            || (policy.kind == CriterionEvidenceRequirement::ValidationExecution
                && policy.freshness == EvidenceFreshness::Current)
    }) {
        let assignment_id = assignment.assignment_id.to_string();
        match observation.as_deref().and_then(|observation| observation.roots.get(&assignment_id)) {
            Some(root) => root.clone(),
            None => {
                let root = sqlx::query_scalar::<_, String>(
                "SELECT canonical_root FROM assignment_repositories WHERE assignment_id = ?",
                ).bind(assignment_id.as_str()).fetch_optional(&mut **transaction).await?;
                if let Some(observation) = observation {
                    observation.roots.insert(assignment_id, root.clone());
                }
                root
            }
        }
    } else { None };
    let matches_reference = |call: &ValidationCall,
                             reference: &crate::CriterionEvidenceRef,
                             kind: CriterionEvidenceKind| {
        call.call_id == reference.call_id
            && cited_call_ids.contains(&call.call_id)
            && reference.workspace_id == assignment.workspace_id
            && reference.kind == kind
            && call.evidence.end_epoch == Some(reference.evidence_epoch)
    };
    let mut fingerprints = BTreeMap::new();
    let mut native_fingerprints = crate::model::NativeInputFingerprints::new();
    let mut evidence = EvidenceObservation::default();
    let mut assessments = Vec::with_capacity(criteria.len());
    for criterion in criteria {
        let policy = &criterion.evidence_policy;
        let requirement = policy.required_evidence.as_deref().unwrap_or_default();
        let result = results.iter().find(|result| result.criterion_id == criterion.id);
        let reference = result.and_then(|result| result.evidence_ref.as_ref());
        if policy.kind == CriterionEvidenceRequirement::ValidationExecution {
            if policy.freshness == EvidenceFreshness::Current {
                let expected = crate::required_command_argv(requirement);
                let find_proof = |call: &ValidationCall| {
                    (call.attempt_id == attempt.attempt_id
                        && call.verified_evidence_kind() == Some(CriterionEvidenceKind::ValidationExecution))
                        .then(|| super::native_command_result(call)).flatten()
                };
                let proof = if let Some(reference) = reference {
                    calls.iter().find(|call| {
                        matches_reference(call, reference, CriterionEvidenceKind::ValidationExecution)
                    }).and_then(find_proof)
                } else if allow_uncited {
                    calls.iter().rev().filter_map(find_proof)
                        .find(|proof| expected.as_ref() == Some(&proof.argv)
                            && root.as_deref().is_some_and(|root| proof
                                .verify_source_operand_at(&proof.argv, std::path::Path::new(root))
                                .is_ok()))
                } else { None };
                let outcome = match (proof, expected, root.as_deref()) {
                    (Some(proof), Some(expected), Some(root))
                        if (allow_uncited || result.is_some_and(|r| r.status == CriterionStatus::Passed))
                            && assignment.required_evidence.iter().any(|required| required == requirement) =>
                    {
                        let root = std::path::Path::new(root);
                        evidence.live = true;
                        let outcome = proof.verify_current_in_observation(
                            &expected, root, root, None, &mut native_fingerprints,
                        ).await;
                        evidence.fixed_gap |= outcome.is_err()
                            && (proof.argv != expected || proof.verify_source_operand_at(&expected, root).is_err());
                        outcome
                    }
                    _ => {
                        evidence.fixed_gap = true;
                        Err("missing cited successful attempt-owned native validation receipt or criterion binding")
                    }
                };
                assessments.push(CriterionAssessment {
                    criterion_id: criterion.id.clone(),
                    satisfied: outcome.is_ok(),
                    reason: outcome.err().unwrap_or(
                        "native validation receipt matches the criterion and current source and binary revisions"
                    ).into(),
                });
                continue;
            }
            let expected = crate::required_command_argv(requirement);
            let owned = |call: &&ValidationCall| {
                call.attempt_id == attempt.attempt_id
                    && call.verified_evidence_kind() == Some(CriterionEvidenceKind::ValidationExecution)
                    && expected.as_ref().is_some_and(|expected| {
                        super::native_command_result(call).is_some_and(|proof| &proof.argv == expected)
                            || call.evidence.validation_result.as_ref()
                                .and_then(|value| value.get("argv"))
                                .and_then(|value| serde_json::from_value::<Vec<String>>(value.clone()).ok())
                                .as_ref() == Some(expected)
                    })
            };
            let call = if let Some(reference) = reference {
                calls.iter().filter(owned).find(|call| {
                    matches_reference(call, reference, CriterionEvidenceKind::ValidationExecution)
                })
            } else if allow_uncited {
                calls.iter().rfind(owned)
            } else { None };
            let satisfied = policy.freshness == EvidenceFreshness::Historical
                && (allow_uncited || result.is_some_and(|result| result.status == CriterionStatus::Passed))
                && assignment.required_evidence.iter().any(|required| required == requirement)
                && call.is_some();
            evidence.fixed_gap |= !satisfied;
            assessments.push(CriterionAssessment {
                criterion_id: criterion.id.clone(),
                satisfied,
                reason: if satisfied {
                    "successful owned exact-command execution; historical applicability only".into()
                } else {
                    let gap = reference_gap(assignment, attempt, requirement, result, reference,
                        cited_call_ids, allow_uncited, calls, CriterionEvidenceKind::ValidationExecution)
                        .unwrap_or_else(|| "cited call is not a successful owned run of the exact required command".into());
                    format!("historical validation_execution requires a cited successful owned exact-command receipt ({gap})")
                },
            });
            continue;
        }
        let call = if let Some(reference) = reference {
            calls.iter().find(|call| {
                matches_reference(call, reference, CriterionEvidenceKind::SourceInspection)
            })
        } else if allow_uncited {
            calls.iter().rev().find(|call| call.command_summary == requirement
                && call.verified_evidence_kind() == Some(CriterionEvidenceKind::SourceInspection))
        } else { None };
        let inspection = call.filter(|call| call.attempt_id == attempt.attempt_id
            && call.command_summary == requirement
            && call.verified_evidence_kind() == Some(CriterionEvidenceKind::SourceInspection))
            .and_then(|call| call.evidence.validation_result.as_ref())
            .and_then(|value| serde_json::from_value::<SourceInspectionResult>(value.clone()).ok())
            .filter(|inspection| requirement.strip_prefix("inspect:") == Some(inspection.path.as_str())
                && assignment.required_evidence.iter().any(|required| required == requirement));
        let mut satisfied = allow_uncited || result.is_some_and(|result| result.status == CriterionStatus::Passed);
        let reason = if let Some(inspection) = inspection.filter(|_| satisfied) {
            if policy.freshness == EvidenceFreshness::Historical {
                "complete native source acquisition; historical applicability only".to_string()
            } else {
                if !fingerprints.contains_key(&inspection.path) {
                    let fingerprint = match &root {
                        Some(root) => {
                            evidence.live = true;
                            current_fingerprint(PathBuf::from(root), inspection.path.clone()).await
                        }
                        None => {
                            evidence.fixed_gap = true;
                            None
                        }
                    };
                    fingerprints.insert(inspection.path.clone(), fingerprint);
                }
                match fingerprints.get(&inspection.path).and_then(Option::as_ref) {
                    Some((hash, bytes)) if hash == &inspection.source_sha256 && *bytes == inspection.bytes => {
                        "complete native source acquisition; current file hash matched at this observation".into()
                    }
                    Some(_) => {
                        satisfied = false;
                        "captured source is stale: current file hash or byte count differs".into()
                    }
                    None => {
                        satisfied = false;
                        "current source could not be verified within the bound repository and read limits".into()
                    }
                }
            }
        } else {
            evidence.fixed_gap = true;
            satisfied = false;
            let gap = reference_gap(assignment, attempt, requirement, result, reference,
                cited_call_ids, allow_uncited, calls, CriterionEvidenceKind::SourceInspection)
                .unwrap_or_else(|| match call {
                    Some(call) if call.command_summary != requirement => format!(
                        "cited call {} acquired `{}`, not `{requirement}`", call.call_id, call.command_summary),
                    Some(call) if call.verified_evidence_kind() != Some(CriterionEvidenceKind::SourceInspection) => format!(
                        "cited call {} is not a successful complete native source acquisition", call.call_id),
                    _ => "the acquired path does not match the inspect:path obligation".into(),
                });
            format!("source_inspection requires a cited, successful, owned native acquisition for the exact inspect:path obligation ({gap})")
        };
        assessments.push(CriterionAssessment { criterion_id: criterion.id.clone(), satisfied, reason });
    }
    Ok((assessments, evidence))
}

/// First unmet citation condition, so a rejected receipt names its correction.
/// Diagnostic only: acceptance is decided by the caller's own predicate.
#[allow(clippy::too_many_arguments)]
fn reference_gap(
    assignment: &Assignment,
    attempt: &Attempt,
    requirement: &str,
    result: Option<&CriterionResult>,
    reference: Option<&crate::CriterionEvidenceRef>,
    cited_call_ids: &[String],
    allow_uncited: bool,
    calls: &[ValidationCall],
    kind: CriterionEvidenceKind,
) -> Option<String> {
    if !allow_uncited && !result.is_some_and(|result| result.status == CriterionStatus::Passed) {
        return Some("criterion result is not passed".into());
    }
    if !assignment.required_evidence.iter().any(|required| required == requirement) {
        return Some(format!("`{requirement}` is not required evidence of the assignment"));
    }
    let Some(reference) = reference else {
        return Some(if allow_uncited {
            format!("no successful owned acquisition of `{requirement}` is recorded in attempt {}", attempt.attempt_id)
        } else {
            "the criterion result cites no evidence_ref".into()
        });
    };
    let Some(call) = calls.iter()
        .find(|call| call.call_id == reference.call_id && call.attempt_id == attempt.attempt_id)
    else {
        return Some(format!(
            "cited call {} is not a recorded call of the bound attempt {}; cite the criterion_evidence ref this attempt's call returned",
            reference.call_id, attempt.attempt_id
        ));
    };
    if !cited_call_ids.contains(&call.call_id) {
        return Some(format!("cited call {} is missing from validation_call_ids", call.call_id));
    }
    if reference.workspace_id != assignment.workspace_id {
        return Some(format!(
            "evidence_ref.workspace_id {} is not the assignment workspace {}",
            reference.workspace_id, assignment.workspace_id
        ));
    }
    if reference.kind != kind {
        return Some("evidence_ref.kind does not match the criterion's evidence policy".into());
    }
    if call.evidence.end_epoch != Some(reference.evidence_epoch) {
        return Some(format!(
            "evidence_epoch {} does not match call {}'s recorded end epoch {}",
            reference.evidence_epoch,
            call.call_id,
            call.evidence.end_epoch.map_or_else(|| "(none)".to_string(), |epoch| epoch.to_string())
        ));
    }
    None
}

pub(super) fn require_passed(
    assessments: &[CriterionAssessment],
    results: &[CriterionResult],
    status: AgentStatusClaim,
    criteria: &[crate::AcceptanceCriterion],
) -> StoreResult<()> {
    // Give the submitting worker all actionable gaps from this observation,
    // without exposing its paths or call IDs through other roots' blockers.
    let mut gaps = assessments.iter().filter(|assessment| !assessment.satisfied
        && (status == AgentStatusClaim::Completed || results.iter().any(|result|
            result.criterion_id == assessment.criterion_id && result.status == CriterionStatus::Passed)));
    let mut details = Vec::new();
    for gap in gaps.by_ref().take(8) {
        let mut detail = format!("{}: {}", gap.criterion_id, gap.reason);
        if let Some(policy) = criteria.iter().find(|criterion| criterion.id == gap.criterion_id)
            .map(|criterion| &criterion.evidence_policy)
            && policy.kind == CriterionEvidenceRequirement::SourceInspection
            && let Some(requirement) = &policy.required_evidence
        {
            let reference = results.iter().find(|result| result.criterion_id == gap.criterion_id)
                .and_then(|result| result.evidence_ref.as_ref());
            detail.push_str(&format!("; required {requirement:?}"));
            if let Some(reference) = reference {
                detail.push_str(&format!(", cited {:?}", reference.call_id));
            }
        }
        details.push(detail);
    }
    if !details.is_empty() {
        let remaining = gaps.count();
        if remaining > 0 {
            details.push(format!("{remaining} additional unmet evidence criteria"));
        }
        return Err(StoreError::CriterionResultsInvalid(details.join("; ")));
    }
    Ok(())
}
