//! Reserve stalled-worker nudges and recover inactive or unstarted attempts.
use super::*;
use crate::NonproductiveRecovery;
use crate::ProductivitySummary;

impl LocalAgentTaskStore {
    async fn reserve_stalled_nudge_impl(
        &self,
        assignment_id: AssignmentId,
        no_progress_before: chrono::DateTime<Utc>,
        expected_attempt_id: Option<AttemptId>,
        reserved_at: chrono::DateTime<Utc>,
    ) -> StoreResult<bool> {
        let mut transaction = self.pool.begin().await?;
        lock_assignment_tx(&mut transaction, assignment_id).await?;
        let attempt = load_current_attempt_tx(&mut transaction, assignment_id).await?;
        if attempt.state != AttemptState::Active
            || expected_attempt_id.is_some_and(|expected| expected != attempt.attempt_id)
            || retained_terminal_exists_tx(&mut transaction, attempt.attempt_id, None).await?
        {
            transaction.commit().await?;
            return Ok(false);
        }
        let assignment = load_assignment_tx(&mut transaction, assignment_id).await?;
        let workspace_id = assignment.workspace_id;
        let now = comparison_now();
        let active_operation = sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS(
                SELECT 1 FROM validation_calls
                WHERE attempt_id = ? AND status = ?
                  AND julianday(json_extract(body_json, '$.evidence.lease_expires_at'))
                      >= julianday(json_extract(?, '$'))
             )",
        )
        .bind(attempt.attempt_id.to_string())
        .bind(encode(&ValidationCallStatus::Running)?)
        .bind(encode(&now)?)
        .fetch_one(&mut *transaction)
        .await?
            != 0;
        if active_operation {
            transaction.commit().await?;
            return Ok(false);
        }
        let updated = sqlx::query(
            "UPDATE workspace_actors
             SET nudge_sent_at = ?
             WHERE workspace_id = ? AND attempt_id = ? AND state <> ?
               AND julianday(json_extract(last_progress_at, '$')) <= julianday(json_extract(?, '$'))
               AND nudge_sent_at IS NULL",
        )
        .bind(encode(&reserved_at)?)
        .bind(workspace_id)
        .bind(attempt.attempt_id.to_string())
        .bind(WorkspaceActorState::Terminal.as_str())
        .bind(encode(&no_progress_before)?)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(updated.rows_affected() == 1)
    }

    async fn recover_nonproductive_assignment_impl(
        &self,
        assignment_id: AssignmentId,
        no_progress_before: chrono::DateTime<Utc>,
        unstarted_owner: Option<Option<String>>,
        expected_attempt_id: Option<AttemptId>,
    ) -> StoreResult<NonproductiveRecovery> {
        let mut transaction = self.pool.begin().await?;
        lock_assignment_tx(&mut transaction, assignment_id).await?;
        let assignment = load_assignment_tx(&mut transaction, assignment_id).await?;
        let attempt = load_current_attempt_tx(&mut transaction, assignment_id).await?;
        if expected_attempt_id.is_some_and(|expected| expected != attempt.attempt_id) {
            return Ok(NonproductiveRecovery::NotEligible);
        }
        if let Some(owner) = &unstarted_owner {
            let eligible: i64 = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM agent_task_bindings WHERE assignment_id = ? AND attempt_id = ? AND thread_id IS NULL AND launch_owner IS ?)")
                .bind(assignment_id.to_string()).bind(attempt.attempt_id.to_string())
                .bind(owner).fetch_one(&mut *transaction).await?;
            if eligible == 0 {
                return Ok(NonproductiveRecovery::NotEligible);
            }
        }
        if attempt.state != AttemptState::Active || attempt.sealed_at.is_some() {
            transaction.commit().await?;
            return Ok(NonproductiveRecovery::NotEligible);
        }
        // Retention takes the same SQLite write lock. Recheck here, not only
        // in the in-process coordinator, and respect even acknowledged rows.
        if retained_terminal_exists_tx(&mut transaction, attempt.attempt_id, None).await? {
            transaction.commit().await?;
            return Ok(NonproductiveRecovery::NotEligible);
        }
        let workspace_id = assignment_workspace_id_tx(&mut transaction, assignment_id).await?;
        let now = comparison_now();
        let recovery_threshold_seconds = u64::try_from(
            now.signed_duration_since(no_progress_before)
                .num_seconds()
                .max(0),
        )
        .unwrap_or(u64::MAX);
        let idle = sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS(
                SELECT 1 FROM workspace_actors
                WHERE workspace_id = ? AND attempt_id = ? AND state <> ?
                  AND julianday(json_extract(last_progress_at, '$'))
                      <= julianday(json_extract(?, '$'))
             )",
        )
        .bind(&workspace_id)
        .bind(attempt.attempt_id.to_string())
        .bind(WorkspaceActorState::Terminal.as_str())
        .bind(encode(&no_progress_before)?)
        .fetch_one(&mut *transaction)
        .await?
            != 0;
        if !idle {
            transaction.commit().await?;
            return Ok(NonproductiveRecovery::NotEligible);
        }
        let active_owned_operation_count =
            active_validation_leases_tx(&mut transaction, attempt.attempt_id, now).await?;
        if active_owned_operation_count > 0 {
            transaction.commit().await?;
            return Ok(NonproductiveRecovery::Suspended(ProductivitySummary {
                active_owned_operation_count,
                cancelled_expired_operation_count: 0,
                recovery_threshold_seconds,
                recovery_policy_version: crate::NONPRODUCTIVE_RECOVERY_POLICY_VERSION,
            }));
        }
        let cancelled_expired_operation_count =
            cancel_expired_validation_leases_tx(&mut transaction, attempt.attempt_id, now).await?;
        let current_epoch = 0;

        let criterion_results = effective_criteria(&assignment, attempt.amendment.as_ref())
            .iter()
            .map(|criterion| crate::CriterionResult {
                evidence_ref: None,
                criterion_id: criterion.id.clone(),
                status: CriterionStatus::NotRun,
                evidence: None,
            })
            .collect();
        let receipt = AgentReceipt {
            assignment_id,
            attempt_id: attempt.attempt_id,
            status: AgentStatusClaim::Abandoned,
            preserved_amendment_contract: None,
            summary: format!(
                "assignment abandoned after {recovery_threshold_seconds} seconds without meaningful progress (recovery policy v{})",
                crate::NONPRODUCTIVE_RECOVERY_POLICY_VERSION
            ),
            criterion_results,
            declared_changes: Vec::new(),
            validation_call_ids: Vec::new(),
            blockers: Vec::new(),
            risks: vec![format!(
                "nonproductive_recovery_policy_version={}",
                crate::NONPRODUCTIVE_RECOVERY_POLICY_VERSION
            )],
            next_action: None,
            evidence_epoch: current_epoch,
            dispatch_manifest_sha256: None,
            handoff_source_manifest: None,
            review_checkpoint: None,
            sealed_at: now,
        };
        sqlx::query("INSERT INTO receipts (attempt_id, assignment_id, status, body_json, sealed_at) VALUES (?, ?, ?, ?, ?)")
            .bind(attempt.attempt_id.to_string())
            .bind(assignment_id.to_string())
            .bind(encode(&receipt.status)?)
            .bind(encode(&receipt)?)
            .bind(encode(&receipt.sealed_at)?)
            .execute(&mut *transaction)
            .await?;
        let updated = sqlx::query(
            "UPDATE attempts SET state = ?, sealed_at = ?
             WHERE attempt_id = ? AND state = ? AND sealed_at IS NULL",
        )
        .bind(encode(&AttemptState::Abandoned)?)
        .bind(encode(&receipt.sealed_at)?)
        .bind(attempt.attempt_id.to_string())
        .bind(encode(&AttemptState::Active)?)
        .execute(&mut *transaction)
        .await?;
        if updated.rows_affected() != 1 {
            transaction.rollback().await?;
            return Ok(NonproductiveRecovery::NotEligible);
        }
        finish_task_actor(&mut transaction, assignment_id).await?;
        append_observation_tx(
            &mut transaction,
            &assignment,
            attempt.attempt_id,
            ObservationKind::Abandoned,
            "nonproductive assignment recovered by the typed heartbeat watcher".to_string(),
            None,
        )
        .await?;

        if let Some(owner) = unstarted_owner {
            sqlx::query("DELETE FROM agent_task_bindings WHERE assignment_id = ? AND attempt_id = ? AND thread_id IS NULL AND launch_owner IS ?")
                .bind(assignment_id.to_string()).bind(attempt.attempt_id.to_string())
                .bind(owner).execute(&mut *transaction).await?;
        }

        transaction.commit().await?;
        Ok(NonproductiveRecovery::Recovered {
            receipt: Box::new(receipt),
            productivity: ProductivitySummary {
                active_owned_operation_count: 0,
                cancelled_expired_operation_count,
                recovery_threshold_seconds,
                recovery_policy_version: crate::NONPRODUCTIVE_RECOVERY_POLICY_VERSION,
            },
        })
    }

    async fn release_stalled_nudge_impl(
        &self,
        assignment_id: AssignmentId,
        expected_attempt_id: Option<AttemptId>,
        reserved_at: Option<chrono::DateTime<Utc>>,
    ) -> StoreResult<bool> {
        let mut transaction = self.pool.begin().await?;
        lock_assignment_tx(&mut transaction, assignment_id).await?;
        let attempt = load_current_attempt_tx(&mut transaction, assignment_id).await?;
        if expected_attempt_id.is_some_and(|expected| expected != attempt.attempt_id) {
            return Ok(false);
        }
        let workspace_id = assignment_workspace_id_tx(&mut transaction, assignment_id).await?;
        let updated = sqlx::query(
            "UPDATE workspace_actors
             SET nudge_sent_at = NULL
             WHERE workspace_id = ? AND attempt_id = ? AND nudge_sent_at IS NOT NULL
               AND (? IS NULL OR nudge_sent_at = ?)",
        )
        .bind(workspace_id)
        .bind(attempt.attempt_id.to_string())
        .bind(reserved_at.as_ref().map(encode).transpose()?)
        .bind(reserved_at.as_ref().map(encode).transpose()?)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(updated.rows_affected() == 1)
    }

    pub async fn unstarted_assignments(
        &self,
        root: &str,
    ) -> StoreResult<Vec<(AssignmentId, Option<String>)>> {
        let rows = sqlx::query("SELECT a.assignment_id, b.launch_owner FROM assignments a JOIN attempts t USING (assignment_id) LEFT JOIN agent_task_bindings b USING (assignment_id) WHERE a.root_session_id = ? AND CASE WHEN json_valid(a.body_json) THEN json_extract(a.body_json, '$.assignment_record_version') = ? ELSE 0 END AND t.state = ? AND t.ordinal = (SELECT MAX(current.ordinal) FROM attempts current WHERE current.assignment_id = a.assignment_id) AND b.thread_id IS NULL")
            .bind(root).bind(ASSIGNMENT_RECORD_VERSION).bind(encode(&AttemptState::Active)?).fetch_all(&self.pool).await?;
        rows.into_iter()
            .map(|row| {
                Ok((
                    parse_persisted_id(
                        &row.get::<String, _>("assignment_id"),
                        "assignments.assignment_id",
                    )?,
                    row.get("launch_owner"),
                ))
            })
            .collect()
    }

    pub fn reserve_stalled_nudge(
        &self,
        assignment_id: AssignmentId,
        no_progress_before: chrono::DateTime<Utc>,
    ) -> TaskStoreFuture<'_, bool> {
        self.reserve_stalled_nudge_for_attempt(
            assignment_id, /*expected_attempt_id*/ None, no_progress_before,
        )
    }

    pub fn reserve_stalled_nudge_for_attempt(
        &self,
        assignment_id: AssignmentId,
        expected_attempt_id: Option<AttemptId>,
        no_progress_before: chrono::DateTime<Utc>,
    ) -> TaskStoreFuture<'_, bool> {
        Box::pin(async move {
            self.reserve_stalled_nudge_impl(
                assignment_id, no_progress_before, expected_attempt_id, comparison_now(),
            ).await
        })
    }

    /// Reserve for a tracked delivery owner. The timestamp distinguishes
    /// this reservation from another after the worker made progress.
    pub async fn reserve_stalled_nudge_owned(
        &self,
        assignment_id: AssignmentId,
        attempt_id: AttemptId,
        no_progress_before: chrono::DateTime<Utc>,
        reserved_at: chrono::DateTime<Utc>,
    ) -> StoreResult<bool> {
        self.reserve_stalled_nudge_impl(
            assignment_id, no_progress_before, Some(attempt_id), reserved_at,
        ).await
    }

    pub fn recover_nonproductive_assignment(
        &self,
        assignment_id: AssignmentId,
        no_progress_before: chrono::DateTime<Utc>,
    ) -> TaskStoreFuture<'_, NonproductiveRecovery> {
        self.recover_nonproductive_assignment_for_attempt(
            assignment_id, /*expected_attempt_id*/ None, no_progress_before,
        )
    }

    /// Settle stalled work only if the attempt observed by the caller still owns
    /// the assignment inside the same transaction as the recovery decision.
    pub fn recover_nonproductive_assignment_for_attempt(
        &self,
        assignment_id: AssignmentId,
        expected_attempt_id: Option<AttemptId>,
        no_progress_before: chrono::DateTime<Utc>,
    ) -> TaskStoreFuture<'_, NonproductiveRecovery> {
        Box::pin(async move {
            let result = self
                .recover_nonproductive_assignment_impl(
                    assignment_id, no_progress_before, /*unstarted_owner*/ None, expected_attempt_id,
                )
                .await;
            if matches!(&result, Ok(NonproductiveRecovery::Recovered { .. })) {
                self.notify_wake_waiters();
            }
            result
        })
    }

    /// Caller must establish that this launch owner is no longer live. The
    /// transaction rechecks its exact attempt/owner and never retires a worker.
    pub async fn recover_unstarted_assignment(
        &self,
        assignment_id: AssignmentId,
        no_progress_before: chrono::DateTime<Utc>,
        owner: Option<String>,
    ) -> StoreResult<NonproductiveRecovery> {
        let result = self.recover_nonproductive_assignment_impl(assignment_id, no_progress_before, Some(owner), /*expected_attempt_id*/ None).await;
        if matches!(&result, Ok(NonproductiveRecovery::Recovered { .. })) { self.notify_wake_waiters(); }
        result
    }

    pub fn release_stalled_nudge(&self, assignment_id: AssignmentId) -> TaskStoreFuture<'_, bool> {
        self.release_stalled_nudge_for_attempt(assignment_id, /*expected_attempt_id*/ None)
    }

    pub fn release_stalled_nudge_for_attempt(
        &self,
        assignment_id: AssignmentId,
        expected_attempt_id: Option<AttemptId>,
    ) -> TaskStoreFuture<'_, bool> {
        Box::pin(async move {
            self.release_stalled_nudge_impl(assignment_id, expected_attempt_id, None).await
        })
    }

    pub async fn release_stalled_nudge_owned(
        &self,
        assignment_id: AssignmentId,
        attempt_id: AttemptId,
        reserved_at: chrono::DateTime<Utc>,
    ) -> StoreResult<bool> {
        self.release_stalled_nudge_impl(assignment_id, Some(attempt_id), Some(reserved_at)).await
    }

    pub async fn stalled_nudge_reservation_is_current(
        &self,
        binding: &AgentTaskBinding,
        reserved_at: chrono::DateTime<Utc>,
    ) -> StoreResult<bool> {
        Ok(sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS(
                SELECT 1 FROM agent_task_bindings b
                JOIN attempts t ON t.attempt_id = b.attempt_id AND t.assignment_id = b.assignment_id
                JOIN workspace_actors w ON w.attempt_id = b.attempt_id
                WHERE b.assignment_id = ? AND b.attempt_id = ? AND b.thread_id IS ?
                    AND b.root_session_id = ? AND b.agent_path = ? AND t.state = ?
                    AND w.state <> ? AND w.nudge_sent_at = ?
                    AND NOT EXISTS(SELECT 1 FROM pending_terminal_outcomes p WHERE p.attempt_id = b.attempt_id)
            )",
        )
        .bind(binding.assignment_id.to_string())
        .bind(binding.attempt_id.to_string())
        .bind(&binding.thread_id)
        .bind(&binding.root_session_id)
        .bind(&binding.agent_path)
        .bind(encode(&AttemptState::Active)?)
        .bind(WorkspaceActorState::Terminal.as_str())
        .bind(encode(&reserved_at)?)
        .fetch_one(&self.pool)
        .await?
            != 0)
    }
}
