//! Live prerequisite authority, using the store's existing root revision owner.
use super::*;
use crate::CriterionEvidenceRef;
use crate::CriterionEvidenceRequirement;
use crate::EvidenceFreshness;
use crate::SourceInspectionResult;
use serde::Deserialize;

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
            return Err(StoreError::InvalidAssignment(format!(
                "plan worker proof batch requires 1–{} citations",
                Self::MAX_PLAN_WORKER_PROOFS,
            )));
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
                return Err(StoreError::CriterionResultsInvalid(format!(
                    "{criterion_id}: worker evidence must match the exact inspection requirement {requirement:?}",
                )));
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
                "plan worker proof requires a scoped write assignment".into(),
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
            .ok_or_else(|| invalid("plan worker proof requires current source_inspection evidence"))?;
        if !crate::is_inspection_requirement(requirement)
            || !assignment.required_evidence.contains(requirement)
        {
            return Err(invalid("plan worker proof requires an admitted inspect:path requirement"));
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
                "plan worker proof requires a completed current attempt".into(),
            ));
        }
        let (receipt, receipt_body) = load_receipt_tx(transaction, &attempt)
            .await?
            .filter(|(receipt, _)| receipt.completes_current_contract(&assignment, &attempt))
            .ok_or_else(|| {
                StoreError::InvalidAssignment(
                    "plan worker proof requires a successful sealed receipt".into(),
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

/// Explicit, attempt-fenced selection; never shorthand for whole-task acceptance.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AcceptanceTarget {
    pub assignment_id: AssignmentId,
    pub attempt_id: AttemptId,
    pub criterion_ids: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct AcceptanceObservation {
    pub target: AcceptanceTarget,
    pub criteria: Vec<crate::CriterionAssessment>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct AcceptanceReadiness {
    pub cursor: String,
    pub satisfied: bool,
    pub observations: Vec<AcceptanceObservation>,
}

/// One root-state registration per subscription, released with the waiter.
/// Register before observing authority, including for cross-process commits.
struct ReadinessWake {
    store: LocalAgentTaskStore,
    waiter: DurableWakeWaiter,
    shutdown: watch::Receiver<bool>,
    observes_live_source: bool,
}

impl ReadinessWake {
    fn register(store: &LocalAgentTaskStore, root: &str) -> Self {
        Self {
            store: store.clone(),
            waiter: store.durable_wake_poller.register(root, true),
            shutdown: store.durable_wake_poller.shutdown.subscribe(),
            observes_live_source: false,
        }
    }

    async fn begin_observation(&mut self) -> StoreResult<sqlx::Transaction<'static, sqlx::Sqlite>> {
        // Acknowledge BEFORE opening the snapshot: never swallow a later commit.
        self.waiter.wake_rx.borrow_and_update();
        if *self.shutdown.borrow() {
            return Err(sqlx::Error::PoolClosed.into());
        }
        self.observes_live_source = false;
        Ok(self.store.pool.begin().await?)
    }

    async fn wait_for_change(&mut self) -> StoreResult<()> {
        tokio::select! {
            changed = self.waiter.wake_rx.changed() => {
                changed.map_err(|_| StoreError::from(sqlx::Error::PoolClosed))
            }
            _ = self.shutdown.changed() => Err(sqlx::Error::PoolClosed.into()),
            // Filesystem-only drift and restoration do not commit a task revision.
            _ = tokio::time::sleep(EXTERNAL_WAKE_RECHECK_INTERVAL), if self.observes_live_source => Ok(()),
        }
    }
}

/// Reuses the root-state poller, with no task lifetime beyond the caller's wait.
pub struct AcceptanceSubscription {
    wake: ReadinessWake,
    root: String,
    caller: Option<(AssignmentId, AttemptId)>,
    targets: Vec<AcceptanceTarget>,
}

impl LocalAgentTaskStore {
    pub async fn subscribe_acceptance(
        &self,
        root: String,
        caller: Option<(AssignmentId, AttemptId)>,
        mut targets: Vec<AcceptanceTarget>,
    ) -> StoreResult<AcceptanceSubscription> {
        if targets.is_empty() {
            return Err(StoreError::InvalidAssignment("acceptance targets cannot be empty".into()));
        }
        targets.sort_by_key(|target| target.assignment_id.to_string());
        let mut seen = HashSet::new();
        for target in &mut targets {
            if !seen.insert(target.assignment_id) || target.criterion_ids.is_empty() {
                return Err(StoreError::InvalidAssignment("acceptance requires unique targets and nonempty criterion selections".into()));
            }
            target.criterion_ids.sort();
            target.criterion_ids.dedup();
        }
        Ok(AcceptanceSubscription {
            wake: ReadinessWake::register(self, &root),
            root,
            caller,
            targets,
        })
    }
}

impl AcceptanceSubscription {
    pub async fn observe(&mut self) -> StoreResult<AcceptanceReadiness> {
        let mut transaction = self.wake.begin_observation().await?;
        if let Some((assignment_id, attempt_id)) = self.caller {
            let assignment = load_assignment_tx(&mut transaction, assignment_id).await?;
            let attempt = load_current_attempt_tx(&mut transaction, assignment_id).await?;
            if assignment.root_session_id != self.root || attempt.attempt_id != attempt_id
                || attempt.state != AttemptState::Active {
                return Err(StoreError::AttemptNotActive(attempt_id));
            }
        }
        let mut observations = Vec::new();
        for target in &self.targets {
            let assignment = load_assignment_tx(&mut transaction, target.assignment_id).await?;
            if assignment.root_session_id != self.root {
                return Err(StoreError::RootSessionMismatch {
                    expected: self.root.clone(), requested: assignment.root_session_id,
                });
            }
            let attempt = load_current_attempt_tx(&mut transaction, target.assignment_id).await?;
            if attempt.attempt_id != target.attempt_id {
                return Err(StoreError::AttemptNotActive(target.attempt_id));
            }
            let criteria = effective_criteria(&assignment, attempt.amendment.as_ref());
            for id in &target.criterion_ids {
                if !criteria.iter().any(|criterion| criterion.id == *id) {
                    return Err(StoreError::InvalidAssignment(format!(
                        "acceptance criterion {id:?} is not in the current attempt contract"
                    )));
                }
            }
            let receipt = load_receipt_tx(&mut transaction, &attempt).await?
                .map(|(receipt, _)| receipt)
                .filter(|receipt| receipt.supports_current_contract(&assignment, &attempt));
            let (assessed, observes_live_source) = source_inspection::assess_selected_tx(
                &mut transaction, &assignment, &attempt,
                receipt.as_ref().map_or(&[], |receipt| receipt.criterion_results.as_slice()),
                receipt.as_ref().map_or(&[], |receipt| receipt.validation_call_ids.as_slice()),
                receipt.is_none() && attempt.state == AttemptState::Active,
                Some(&target.criterion_ids),
            ).await?;
            self.wake.observes_live_source |= observes_live_source;
            let selected = target.criterion_ids.iter().map(|id| {
                assessed.iter().find(|assessment| assessment.criterion_id == *id).cloned()
                    .unwrap_or_else(|| crate::CriterionAssessment {
                        criterion_id: id.clone(),
                        satisfied: receipt.as_ref().is_some_and(|receipt|
                            receipt.criterion_results.iter().any(|result|
                                result.criterion_id == *id && result.status == CriterionStatus::Passed)),
                        reason: "explicit report_only policy; sealed claim, not independent verification".into(),
                    })
            }).collect();
            observations.push(AcceptanceObservation { target: target.clone(), criteria: selected });
        }
        transaction.rollback().await?;
        let cursor = hash_bytes(&serde_json::to_vec(&observations)?);
        Ok(AcceptanceReadiness {
            cursor,
            satisfied: observations.iter().all(|observation| observation.criteria.iter().all(|criterion| criterion.satisfied)),
            observations,
        })
    }

    /// Initial status, then one notification per distinct satisfied selection.
    /// No receipt, gate, sibling operation or task state is changed by a wake.
    pub async fn next(&mut self, after_cursor: Option<&str>) -> StoreResult<AcceptanceReadiness> {
        loop {
            let state = self.observe().await?;
            if after_cursor.is_none() || state.satisfied && after_cursor != Some(state.cursor.as_str()) {
                return Ok(state);
            }
            self.wake.wait_for_change().await?;
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DependencyReadiness {
    pub assignment_id: AssignmentId,
    pub attempt_id: AttemptId,
    /// Observation revision, not permission to reuse acceptance after a mutation.
    pub revision: i64,
    /// Semantic identity: unrelated root updates do not redeliver readiness.
    pub cursor: String,
    pub ready: bool,
    pub blockers: Vec<DependencyBlocker>,
}

/// Dropping the subscription releases its poller interest; no detached worker.
pub struct DependencySubscription {
    wake: ReadinessWake,
    assignment_id: AssignmentId,
    attempt_id: AttemptId,
}

impl LocalAgentTaskStore {
    pub async fn subscribe_dependency_readiness(
        &self,
        assignment_id: AssignmentId,
        attempt_id: AttemptId,
    ) -> StoreResult<DependencySubscription> {
        let mut transaction = self.pool.begin().await?;
        let assignment = load_assignment_tx(&mut transaction, assignment_id).await?;
        transaction.rollback().await?;
        Ok(DependencySubscription {
            wake: ReadinessWake::register(self, &assignment.root_session_id),
            assignment_id,
            attempt_id,
        })
    }
}

impl DependencySubscription {
    pub async fn observe(&mut self) -> StoreResult<DependencyReadiness> {
        let mut transaction = self.wake.begin_observation().await?;
        let assignment = load_assignment_tx(&mut transaction, self.assignment_id).await?;
        let attempt = load_current_attempt_tx(&mut transaction, self.assignment_id).await?;
        if attempt.attempt_id != self.attempt_id || attempt.state != AttemptState::Active {
            return Err(StoreError::AttemptNotActive(self.attempt_id));
        }
        let revision = sqlx::query_scalar::<_, i64>(
            "SELECT revision FROM root_task_state_revision WHERE root_session_id = ?",
        ).bind(&assignment.root_session_id).fetch_one(&mut *transaction).await?;
        let captured = load_dependency_admissions_tx(&mut transaction, self.assignment_id).await?;
        let blockers = observe_dependency_authority_tx(
            &mut transaction, &assignment, &captured, &mut self.wake.observes_live_source,
        ).await?;
        transaction.rollback().await?;
        let cursor = hash_bytes(serde_json::to_vec(&(self.assignment_id, self.attempt_id, &blockers))?.as_slice());
        Ok(DependencyReadiness {
            assignment_id: self.assignment_id, attempt_id: self.attempt_id,
            revision, cursor, ready: blockers.is_empty(), blockers,
        })
    }

    /// Initial observation, or the next semantic change after a delivered cursor.
    /// Cancellation is owned by the caller dropping this future/subscription.
    pub async fn next(&mut self, after_cursor: Option<&str>) -> StoreResult<DependencyReadiness> {
        loop {
            let state = self.observe().await?;
            if after_cursor != Some(state.cursor.as_str()) {
                return Ok(state);
            }
            tracing::trace!(target: "codex_storage_runtime", stage = "dependency_wait_parked",
                assignment_id = %self.assignment_id, observes_live_source = self.wake.observes_live_source);
            self.wake.wait_for_change().await?;
        }
    }
}
