//! Decides whether the file reads that a receipt cites are recorded, complete and still current.
//! It records nothing and does not judge what the source means.

mod source_acquisition;

use super::effective_criteria;
use crate::{AcceptanceCriterion, AgentStatusClaim, Assignment, Attempt, CriterionAssessment,
    CriterionEvidenceRequirement, CriterionResult, CriterionStatus, SourceInspectionResult,
    StoreError, StoreResult, ValidationCall};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use source_acquisition::current_fingerprint;

/// Rows ONE validation operation has read inside its single transaction: one
/// DAG authority observation or one proof batch. That operation creates it and
/// drops it; it is never carried into a retry, a later poll or another
/// transaction. File contents are not rows: every assessment hashes them again.
#[derive(Default)]
pub(super) struct SourceObservation {
    // Keyed by the statement's exact bindings.
    roots: BTreeMap<String, Option<String>>,
    calls: BTreeMap<(String, String), Arc<Vec<ValidationCall>>>,
}

// A successful live check must still wake on change. Conversely, a missing
// citation in a sealed receipt cannot be restored by changing the filesystem.
#[derive(Default)]
pub(super) struct EvidenceObservation {
    pub(super) live: bool,
    pub(super) fixed_gap: bool,
}

fn inspection_criteria(criteria: &[AcceptanceCriterion]) -> impl Iterator<Item = &AcceptanceCriterion> {
    criteria
        .iter()
        .filter(|criterion| criterion.evidence_policy.kind == CriterionEvidenceRequirement::SourceInspection)
}

/// Assesses the results after loading the calls that they cite.
pub(super) async fn assess_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment: &Assignment,
    attempt: &Attempt,
    results: &[CriterionResult],
    observation: &mut SourceObservation,
) -> StoreResult<(Vec<CriterionAssessment>, EvidenceObservation)> {
    let criteria = effective_criteria(assignment, attempt.amendment.as_ref());
    let cited = inspection_criteria(&criteria)
        .filter_map(|criterion| results.iter().find(|result| result.criterion_id == criterion.id))
        .filter_map(|result| result.evidence_ref.as_ref())
        .map(|reference| reference.call_id.as_str())
        .collect::<Vec<_>>();
    let calls = if cited.is_empty() {
        Arc::default()
    } else {
        let key = (attempt.attempt_id.to_string(), super::encode(&cited)?);
        match observation.calls.get(&key) {
            Some(calls) => calls.clone(),
            None => {
                let calls = Arc::new(sqlx::query_scalar::<_, String>(
                    "SELECT body_json FROM validation_calls WHERE attempt_id = ?
                     AND call_id IN (SELECT value FROM json_each(?))",
                ).bind(key.0.as_str()).bind(key.1.as_str()).fetch_all(&mut **transaction).await?
                 .into_iter().map(|body| super::decode::<ValidationCall>(&body)).collect::<StoreResult<Vec<_>>>()?);
                observation.calls.insert(key, calls.clone());
                calls
            }
        }
    };
    assess_calls_tx(transaction, assignment, attempt, results, &calls, observation).await
}

const READ_IS_CURRENT: &str = "the complete file was read and is unchanged since";
const FILE_CHANGED_AFTER_READ: &str = "the file has changed since the cited read";
const FILE_NOT_COMPARED: &str =
    "the file's current content could not be compared with the cited read: it is missing, unreadable, outside the repository or too large";

/// Assesses the results against calls that the caller loaded in this transaction.
pub(super) async fn assess_calls_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment: &Assignment,
    attempt: &Attempt,
    results: &[CriterionResult],
    calls: &[ValidationCall],
    observation: &mut SourceObservation,
) -> StoreResult<(Vec<CriterionAssessment>, EvidenceObservation)> {
    let mut assessments = Vec::new();
    let mut evidence = EvidenceObservation::default();
    let effective = effective_criteria(assignment, attempt.amendment.as_ref());
    let mut criteria = inspection_criteria(&effective).peekable();
    if criteria.peek().is_none() {
        return Ok((assessments, evidence));
    }
    let assignment_id = assignment.assignment_id.to_string();
    let root = match observation.roots.get(&assignment_id) {
        Some(root) => root.clone(),
        None => {
            let root = sqlx::query_scalar::<_, String>(
                "SELECT canonical_root FROM assignment_repositories WHERE assignment_id = ?",
            ).bind(assignment_id.as_str()).fetch_optional(&mut **transaction).await?;
            observation.roots.insert(assignment_id, root.clone());
            root
        }
    };
    let mut fingerprints = BTreeMap::new();
    for criterion in criteria {
        let result = results.iter().find(|result| result.criterion_id == criterion.id);
        let requirement = criterion.evidence_policy.required_evidence.as_deref().unwrap_or_default();
        let (satisfied, reason) = match cited_read(assignment, attempt, requirement, result, calls) {
            Ok(read) => {
                if !fingerprints.contains_key(&read.path) {
                    let fingerprint = match &root {
                        Some(root) => {
                            evidence.live = true;
                            current_fingerprint(PathBuf::from(root), read.path.clone()).await
                        }
                        None => {
                            evidence.fixed_gap = true;
                            None
                        }
                    };
                    fingerprints.insert(read.path.clone(), fingerprint);
                }
                match fingerprints.get(&read.path).and_then(Option::as_ref) {
                    Some((hash, bytes)) if hash == &read.source_sha256 && *bytes == read.bytes => {
                        (true, READ_IS_CURRENT.to_string())
                    }
                    Some(_) => (false, FILE_CHANGED_AFTER_READ.to_string()),
                    None => (false, FILE_NOT_COMPARED.to_string()),
                }
            }
            Err(gap) => {
                evidence.fixed_gap = true;
                (false, gap)
            }
        };
        assessments.push(CriterionAssessment { criterion_id: criterion.id.clone(), satisfied, reason });
    }
    Ok((assessments, evidence))
}

/// The complete read of the required file that the result cites, or why there is none.
/// The reason names what the worker has to correct.
fn cited_read<'a>(
    assignment: &Assignment,
    attempt: &Attempt,
    requirement: &str,
    result: Option<&CriterionResult>,
    calls: &'a [ValidationCall],
) -> Result<&'a SourceInspectionResult, String> {
    let Some(result) = result.filter(|result| result.status == CriterionStatus::Passed) else {
        return Err("the criterion is not reported as passed".into());
    };
    if !assignment.required_evidence.iter().any(|required| required == requirement) {
        return Err(format!("`{requirement}` is not required evidence of the assignment"));
    }
    let Some(reference) = &result.evidence_ref else {
        return Err("the attempt has no complete read of the required file to cite".into());
    };
    let Some(call) = calls.iter()
        .find(|call| call.call_id == reference.call_id && call.attempt_id == attempt.attempt_id)
    else {
        return Err(format!(
            "cited call {} is not a recorded call of attempt {}", reference.call_id, attempt.attempt_id));
    };
    if call.command_summary != requirement {
        return Err(format!(
            "cited call {} belongs to `{}`, not `{requirement}`", call.call_id, call.command_summary));
    }
    if !call.is_intact_inspection() {
        return Err(format!("the record of cited call {} is damaged", call.call_id));
    }
    Ok(&call.evidence.validation_result)
}

pub(super) fn require_passed(
    assessments: &[CriterionAssessment],
    results: &[CriterionResult],
    status: AgentStatusClaim,
    criteria: &[AcceptanceCriterion],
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
