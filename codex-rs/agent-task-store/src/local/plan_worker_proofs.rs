//! Owns verification of the worker receipt evidence that a root plan cites.

use serde::Deserialize;

use crate::CriterionEvidenceRef;
use crate::CriterionEvidenceRequirement;
use crate::EvidenceFreshness;
use crate::SourceInspectionResult;
use crate::local::*;

/// Exact attempt-owned receipt evidence requested by a root plan disposition.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PlanWorkerProofTarget {
    pub assignment_id: AssignmentId,
    pub attempt_id: AttemptId,
    pub criterion_id: String,
}

/// A completed worker's sealed citation whose source matched at observation.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct VerifiedPlanWorkerProof {
    pub target: PlanWorkerProofTarget,
    pub requirement: String,
    pub receipt_sha256: String,
    pub evidence_ref: CriterionEvidenceRef,
    pub source_sha256: String,
    pub source_bytes: u64,
}

const PROOF_NEEDS_SCOPED_WRITE: &str = "plan worker proof requires a scoped write assignment";
const PROOF_NEEDS_CURRENT_INSPECTION: &str = "plan worker proof requires current source_inspection evidence";
const PROOF_NEEDS_ADMITTED_INSPECTION: &str =
    "plan worker proof requires an admitted inspect:path requirement";
const PROOF_NEEDS_COMPLETED_ATTEMPT: &str = "plan worker proof requires a completed current attempt";
const PROOF_NEEDS_SEALED_RECEIPT: &str = "plan worker proof requires a successful sealed receipt";

fn proof_batch_size() -> String {
    format!(
        "plan worker proof batch requires 1–{} citations",
        LocalAgentTaskStore::MAX_PLAN_WORKER_PROOFS,
    )
}

fn worker_evidence_must_match(criterion_id: &str, requirement: impl std::fmt::Debug) -> String {
    format!("{criterion_id}: worker evidence must match the exact inspection requirement {requirement:?}")
}

impl LocalAgentTaskStore {
    pub const MAX_PLAN_WORKER_PROOFS: usize = 8;

    /// Verify every citation in one SQLite snapshot. Promote that exact snapshot
    /// to a writer before returning, and keep it through durable plan publication
    /// so an amendment or verdict cannot supersede the proof. The caller takes
    /// its publication gate first and must not mutate task state while guarded.
    pub async fn guard_plan_worker_proofs(
        &self,
        root_session_id: &str,
        repository_root: &Path,
        targets: &[PlanWorkerProofTarget],
    ) -> StoreResult<(Vec<VerifiedPlanWorkerProof>, sqlx::Transaction<'static, sqlx::Sqlite>)> {
        if targets.is_empty() || targets.len() > Self::MAX_PLAN_WORKER_PROOFS {
            return Err(StoreError::InvalidAssignment(proof_batch_size()));
        }
        let repository = repository_identity_async(repository_root).await?;
        source_sensitive_write(|eager| {
            Box::pin(self.prepare_plan_worker_proofs(root_session_id, &repository, targets, eager))
        }).await
    }

    async fn prepare_plan_worker_proofs(
        &self,
        root_session_id: &str,
        repository: &RepositoryIdentity,
        targets: &[PlanWorkerProofTarget],
        eager: bool,
    ) -> StoreResult<(Vec<VerifiedPlanWorkerProof>, sqlx::Transaction<'static, sqlx::Sqlite>)> {
        let mut transaction = self.pool.begin_with(
            if eager { "BEGIN IMMEDIATE" } else { "BEGIN DEFERRED" }
        ).await?;
        let mut proofs = Vec::with_capacity(targets.len());
        // One batch is one read-only operation in this transaction, until the
        // promotion below. A retry begins a new transaction and a new observation.
        let mut observation = DependencyObservation::settlement();
        for target in targets {
            proofs.push(
                Self::verify_plan_worker_proof_tx(
                    &mut transaction,
                    root_session_id,
                    repository,
                    target,
                    &mut observation,
                )
                .await?,
            );
        }
        if !eager {
            lock_attempt_for_tx(&mut transaction, targets[0].attempt_id, RecordAccess::Settlement).await
                .map_err(source_promotion_error)?;
        }
        Ok((proofs, transaction))
    }

    /// Registration binds an existing criterion, not a receipt. Corrections
    /// may append criteria but cannot replace the policy for this identity.
    pub async fn validate_plan_worker_requirements(
        &self,
        root_session_id: &str,
        repository_root: &Path,
        requirements: &[(AssignmentId, &str, &str)],
    ) -> StoreResult<()> {
        let repository = repository_identity_async(repository_root).await?;
        let mut transaction = self.pool.begin().await?;
        for &(assignment_id, criterion_id, expected) in requirements {
            let (_, _, requirement) = Self::plan_worker_criterion_tx(
                &mut transaction, root_session_id, &repository, assignment_id, criterion_id, RecordAccess::Live,
            ).await?;
            if requirement != expected {
                return Err(StoreError::CriterionResultsInvalid(worker_evidence_must_match(criterion_id, requirement)));
            }
        }
        transaction.rollback().await?;
        Ok(())
    }

    /// Re-observe retained claims in one read snapshot without reserving the
    /// writer or rejecting unrelated rows when an individual claim is stale.
    pub async fn observe_plan_worker_proofs(
        &self,
        root_session_id: &str,
        repository_root: &Path,
        targets: &[&PlanWorkerProofTarget],
    ) -> StoreResult<HashMap<PlanWorkerProofTarget, StoreResult<VerifiedPlanWorkerProof>>> {
        let repository = repository_identity_async(repository_root).await?;
        let mut transaction = self.pool.begin().await?;
        let mut observation = DependencyObservation::settlement();
        let mut proofs = HashMap::new();
        for &target in targets {
            if let hash_map::Entry::Vacant(entry) = proofs.entry(target.clone()) {
                let proof = Self::verify_plan_worker_proof_tx(
                    &mut transaction, root_session_id, &repository, target, &mut observation,
                ).await;
                entry.insert(proof);
            }
        }
        transaction.rollback().await?;
        Ok(proofs)
    }

    async fn plan_worker_criterion_tx(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        root_session_id: &str,
        repository: &RepositoryIdentity,
        assignment_id: AssignmentId,
        criterion_id: &str,
        access: RecordAccess,
    ) -> StoreResult<(Assignment, Attempt, String)> {
        let assignment = load_assignment_for_tx(transaction, assignment_id, access).await?;
        if assignment.root_session_id != root_session_id {
            return Err(StoreError::RootSessionMismatch {
                expected: root_session_id.to_owned(),
                requested: assignment.root_session_id,
            });
        }
        if assignment.assignment_kind != AssignmentKind::ScopedWrite {
            return Err(StoreError::InvalidAssignment(
                PROOF_NEEDS_SCOPED_WRITE.into(),
            ));
        }
        let root = sqlx::query_scalar::<_, String>(
            "SELECT canonical_root FROM assignment_repositories WHERE assignment_id = ?",
        )
        .bind(assignment_id.to_string())
        .fetch_optional(&mut **transaction)
        .await?
        .ok_or(StoreError::RepositoryBindingMissing(assignment_id))?;
        if Path::new(&root) != repository.canonical_root.as_path()
            || assignment.workspace_id != repository.workspace_id
            || assignment.repository_id != repository.id
        {
            return Err(StoreError::RepositoryMismatch(assignment_id));
        }

        let attempt = load_current_attempt_for_tx(transaction, assignment_id, access).await?;
        let invalid = |detail: &str| {
            StoreError::CriterionResultsInvalid(format!("{criterion_id}: {detail}"))
        };
        let effective = effective_criteria(&assignment, attempt.amendment.as_ref());
        let mut criteria = effective.iter()
            .filter(|criterion| criterion.id == criterion_id);
        let criterion = criteria
            .next()
            .ok_or_else(|| invalid("criterion is not in the current attempt contract"))?;
        if criteria.next().is_some() {
            return Err(invalid("criterion is ambiguous in the current attempt contract"));
        }
        let policy = &criterion.evidence_policy;
        let requirement = policy.required_evidence.as_ref()
            .filter(|_| policy.kind == CriterionEvidenceRequirement::SourceInspection
                && policy.freshness == EvidenceFreshness::Current)
            .ok_or_else(|| invalid(PROOF_NEEDS_CURRENT_INSPECTION))?;
        if !crate::is_inspection_requirement(requirement)
            || !assignment.required_evidence.contains(requirement)
        {
            return Err(invalid(PROOF_NEEDS_ADMITTED_INSPECTION));
        }
        let requirement = requirement.clone();
        Ok((assignment, attempt, requirement))
    }

    async fn verify_plan_worker_proof_tx(
        transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
        root_session_id: &str,
        repository: &RepositoryIdentity,
        target: &PlanWorkerProofTarget,
        observation: &mut DependencyObservation,
    ) -> StoreResult<VerifiedPlanWorkerProof> {
        let (assignment, attempt, requirement) = Self::plan_worker_criterion_tx(
            transaction, root_session_id, repository, target.assignment_id, &target.criterion_id, RecordAccess::Settlement,
        ).await?;
        if attempt.attempt_id != target.attempt_id {
            return Err(StoreError::AttemptNotActive(target.attempt_id));
        }
        if attempt.state != AttemptState::Completed
            || gates::has_negative_verdict_tx(transaction, attempt.attempt_id).await?
            || gates::load_gates_tx(transaction, assignment.assignment_id).await?.iter().any(|gate|
                !GateKind::ATTEMPT_SCOPED.contains(&gate.kind) && GateStatus::REJECTED.contains(&gate.status))
        {
            return Err(StoreError::InvalidAssignment(
                PROOF_NEEDS_COMPLETED_ATTEMPT.into(),
            ));
        }
        let (receipt, receipt_body) = load_receipt_tx(transaction, &attempt)
            .await?
            .filter(|(receipt, _)| receipt.completes_current_contract(&assignment, &attempt))
            .ok_or_else(|| {
                StoreError::InvalidAssignment(
                    PROOF_NEEDS_SEALED_RECEIPT.into(),
                )
            })?;

        let admissions = load_dependency_admissions_tx(transaction, assignment.assignment_id).await?;
        let blockers = observe_dependency_authority_observed_tx(
            transaction, &assignment, &admissions, &mut false, observation,
        ).await?;
        if !blockers.is_empty() {
            return Err(StoreError::DependencyBlocked { blockers });
        }

        let invalid = |detail: &str| {
            StoreError::CriterionResultsInvalid(format!("{}: {detail}", target.criterion_id))
        };
        let mut results = receipt
            .criterion_results
            .iter()
            .filter(|result| result.criterion_id == target.criterion_id);
        let result = results
            .next()
            .filter(|result| result.status == CriterionStatus::Passed)
            .ok_or_else(|| invalid("sealed receipt does not pass the selected criterion"))?;
        if results.next().is_some() {
            return Err(invalid("sealed receipt contains duplicate results for the selected criterion"));
        }
        let reference = result
            .evidence_ref
            .as_ref()
            .ok_or_else(|| invalid("sealed criterion does not cite native evidence"))?;
        let call_body = sqlx::query_scalar::<_, String>(
            "SELECT body_json FROM validation_calls
             WHERE call_id = ? AND attempt_id = ? AND status = ?",
        )
        .bind(&reference.call_id)
        .bind(attempt.attempt_id.to_string())
        .bind(encode(&ValidationCallStatus::Succeeded)?)
        .fetch_optional(&mut **transaction)
        .await?
        .ok_or_else(|| invalid("citation does not name a successful call owned by this attempt"))?;
        let call: ValidationCall = decode(&call_body)?;
        // Supply only the selected result and call: unrelated criteria cannot
        // select an uncited call or force extra live-source checks.
        let (assessments, _) = source_inspection::assess_with_calls_observed_tx(
            transaction,
            &assignment,
            &attempt,
            std::slice::from_ref(result),
            &receipt.validation_call_ids,
            false,
            std::slice::from_ref(&call),
            &mut observation.sources,
        )
        .await?;
        let assessment = assessments
            .iter()
            .find(|assessment| assessment.criterion_id == target.criterion_id)
            .ok_or_else(|| invalid("selected criterion has no source assessment"))?;
        if !assessment.satisfied {
            return Err(invalid(&assessment.reason));
        }
        let inspection: SourceInspectionResult = serde_json::from_value(
            call.evidence
                .validation_result
                .ok_or_else(|| invalid("successful assessment has no source evidence"))?,
        )?;
        // The native acquisition records a canonical repository-relative path.
        // A redirected name does not become the same source by matching bytes.
        let expected_path = repository.canonical_root.join(&inspection.path);
        if tokio::fs::canonicalize(&expected_path).await.as_ref().ok() != Some(&expected_path) {
            return Err(invalid("captured source path is no longer canonical in the bound repository"));
        }
        Ok(VerifiedPlanWorkerProof {
            target: target.clone(),
            requirement,
            receipt_sha256: hash_bytes(receipt_body.as_bytes()),
            evidence_ref: reference.clone(),
            source_sha256: inspection.source_sha256,
            source_bytes: inspection.bytes,
        })
    }
}
