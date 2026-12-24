//! Reserve stalled-worker nudges and recover inactive or unstarted attempts.
use super::*;
use crate::NonproductiveRecovery;
use crate::ProductivitySummary;

enum RecoveryTarget {
    Stalled(AttemptId),
    Unstarted { owner: Option<String> },
}

async fn delete_provisional_binding_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
    attempt_id: AttemptId,
    owner: Option<&str>,
) -> StoreResult<()> {
    sqlx::query(
        "DELETE FROM agent_task_bindings
         WHERE assignment_id = ? AND attempt_id = ? AND thread_id IS NULL AND launch_owner IS ?",
    )
    .bind(assignment_id.to_string())
    .bind(attempt_id.to_string())
    .bind(owner)
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

impl LocalAgentTaskStore {
    /// Reserve for a tracked delivery owner. The timestamp distinguishes
    /// this reservation from another after the worker made progress.
    pub async fn reserve_stalled_nudge_owned(
        &self,
        assignment_id: AssignmentId,
        attempt_id: AttemptId,
        no_progress_before: chrono::DateTime<Utc>,
        reserved_at: chrono::DateTime<Utc>,
    ) -> StoreResult<bool> {
        let mut transaction = self.pool.begin().await?;
        lock_assignment_tx(&mut transaction, assignment_id).await?;
        let attempt = load_current_attempt_tx(&mut transaction, assignment_id).await?;
        if attempt.state != AttemptState::Active
            || attempt_id != attempt.attempt_id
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
        target: RecoveryTarget,
    ) -> StoreResult<NonproductiveRecovery> {
        let mut transaction = self.pool.begin().await?;
        lock_assignment_tx(&mut transaction, assignment_id).await?;
        let assignment = load_assignment_tx(&mut transaction, assignment_id).await?;
        let attempt = load_current_attempt_tx(&mut transaction, assignment_id).await?;
        match &target {
            RecoveryTarget::Stalled(expected) => {
                if *expected != attempt.attempt_id {
                    return Ok(NonproductiveRecovery::NotEligible);
                }
            }
            RecoveryTarget::Unstarted { owner } => {
                let eligible: i64 = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM agent_task_bindings WHERE assignment_id = ? AND attempt_id = ? AND thread_id IS NULL AND launch_owner IS ?)")
                    .bind(assignment_id.to_string()).bind(attempt.attempt_id.to_string())
                    .bind(owner).fetch_one(&mut *transaction).await?;
                if eligible == 0 {
                    return Ok(NonproductiveRecovery::NotEligible);
                }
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
        let receipt = receipts::abandoned_receipt(
            &assignment,
            &attempt,
            format!(
                "assignment abandoned after {recovery_threshold_seconds} seconds without meaningful progress (recovery policy v{})",
                crate::NONPRODUCTIVE_RECOVERY_POLICY_VERSION
            ),
            vec![format!(
                "nonproductive_recovery_policy_version={}",
                crate::NONPRODUCTIVE_RECOVERY_POLICY_VERSION
            )],
            now,
        );
        receipts::insert_receipt_tx(&mut transaction, &receipt).await?;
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

        if let RecoveryTarget::Unstarted { owner } = target {
            delete_provisional_binding_tx(
                &mut transaction,
                assignment_id,
                attempt.attempt_id,
                owner.as_deref(),
            )
            .await?;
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

    pub async fn release_stalled_nudge_owned(
        &self,
        assignment_id: AssignmentId,
        attempt_id: AttemptId,
        reserved_at: chrono::DateTime<Utc>,
    ) -> StoreResult<bool> {
        let mut transaction = self.pool.begin().await?;
        lock_assignment_tx(&mut transaction, assignment_id).await?;
        let attempt = load_current_attempt_tx(&mut transaction, assignment_id).await?;
        if attempt_id != attempt.attempt_id {
            return Ok(false);
        }
        let workspace_id = assignment_workspace_id_tx(&mut transaction, assignment_id).await?;
        let updated = sqlx::query(
            "UPDATE workspace_actors
             SET nudge_sent_at = NULL
             WHERE workspace_id = ? AND attempt_id = ? AND nudge_sent_at = ?",
        )
        .bind(workspace_id)
        .bind(attempt.attempt_id.to_string())
        .bind(encode(&reserved_at)?)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(updated.rows_affected() == 1)
    }

    /// Retired launches cannot be sealed by this build. Current launches
    /// qualify only after rollback sealed abandonment but lost the unbind.
    pub async fn release_stale_launch_bindings<F>(
        &self,
        root: &str,
        agent_path: Option<&str>,
        owner_is_live: impl Fn(String) -> F,
        released: impl Fn(AssignmentId) + Clone + Send + 'static,
    ) -> StoreResult<()>
    where
        F: Future<Output = StoreResult<bool>>,
    {
        // The lease and both progress clocks must independently be stale.
        let now = comparison_now();
        let cutoff = encode(&(now - chrono::Duration::seconds(crate::DEFAULT_WORKSPACE_LEASE_SECONDS)))?;
        let as_of = encode(&now)?;
        let active = encode(&AttemptState::Active)?;
        let abandoned = encode(&AttemptState::Abandoned)?;
        let stale = |path: Option<String>| {
            sqlx::query_as::<_, (String, String, String, Option<String>)>(
                "SELECT b.assignment_id, b.attempt_id, b.agent_path, b.launch_owner
                 FROM agent_task_bindings b
                 JOIN assignments a USING (assignment_id, root_session_id)
                 JOIN attempts t USING (assignment_id, attempt_id)
                 JOIN assignment_repositories r USING (assignment_id)
                 JOIN workspace_actors w USING (workspace_id, assignment_id, attempt_id, root_session_id)
                 WHERE b.root_session_id = ? AND (? IS NULL OR b.agent_path = ?)
                   AND b.thread_id IS NULL
                   AND CASE WHEN json_valid(a.body_json)
                            THEN json_type(a.body_json, '$.assignment_record_version') = 'integer'
                             AND (json_extract(a.body_json, '$.assignment_record_version') = ?
                               OR (json_extract(a.body_json, '$.assignment_record_version') = ? AND t.state = ?))
                            ELSE 0 END
                   AND t.ordinal = (SELECT MAX(ordinal) FROM attempts WHERE assignment_id = b.assignment_id)
                   AND ((t.state = ? AND t.sealed_at IS NULL AND w.state = ?)
                     OR (t.state = ? AND t.sealed_at IS NOT NULL AND w.state = ?))
                   AND julianday(json_extract(b.updated_at, '$')) <= julianday(json_extract(?, '$'))
                   AND julianday(json_extract(w.last_progress_at, '$')) <= julianday(json_extract(?, '$'))
                   AND (w.lease_expires_at IS NULL
                        OR julianday(json_extract(w.lease_expires_at, '$')) <= julianday(json_extract(?, '$')))",
            )
            .bind(root)
            .bind(path.clone())
            .bind(path)
            .bind(RETIRED_ASSIGNMENT_RECORD_VERSION)
            .bind(ASSIGNMENT_RECORD_VERSION)
            .bind(&abandoned)
            .bind(&active)
            .bind(WorkspaceActorState::Active.as_str())
            .bind(&abandoned)
            .bind(WorkspaceActorState::Terminal.as_str())
            .bind(&cutoff)
            .bind(&cutoff)
            .bind(&as_of)
        };
        let candidates = stale(agent_path.map(str::to_owned)).fetch_all(&self.pool).await?;
        for candidate in candidates {
            let (assignment, attempt, path, owner) = &candidate;
            if let Some(owner) = owner
                && owner_is_live(owner.clone()).await?
            {
                continue;
            }
            let assignment: AssignmentId = parse_persisted_id(assignment, "agent_task_bindings.assignment_id")?;
            let attempt: AttemptId = parse_persisted_id(attempt, "agent_task_bindings.attempt_id")?;
            // Never hold SQLite's writer lock over the launch-lease probe.
            // The unique root/path must still name exactly the observed launch.
            let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
            let current = stale(Some(path.clone())).fetch_optional(&mut *transaction).await?;
            if current.as_ref() == Some(&candidate)
                && !retained_terminal_exists_tx(&mut transaction, attempt, None).await?
                && active_validation_leases_tx(&mut transaction, attempt, now).await? == 0
            {
                sqlx::query(
                    "INSERT INTO released_launch_bindings
                     SELECT assignment_id, attempt_id, root_session_id, agent_path, task_name, thread_id, bound_at, updated_at, launch_owner FROM agent_task_bindings WHERE assignment_id = ? AND attempt_id = ?
                       AND thread_id IS NULL AND launch_owner IS ?",
                ).bind(assignment.to_string()).bind(attempt.to_string()).bind(owner.as_deref())
                    .execute(&mut *transaction).await?;
                delete_provisional_binding_tx(&mut transaction, assignment, attempt, owner.as_deref()).await?;
                // Do not let cancellation detach the commit from cache invalidation.
                let released = released.clone();
                let store = self.clone();
                tokio::spawn(async move {
                    transaction.commit().await?;
                    released(assignment);
                    store.notify_wake_waiters();
                    Ok::<_, StoreError>(())
                }).await.map_err(std::io::Error::other)??;
            } else {
                transaction.rollback().await?;
            }
        }
        Ok(())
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

    /// Settle stalled work only if the attempt observed by the caller still owns
    /// the assignment inside the same transaction as the recovery decision.
    pub fn recover_nonproductive_assignment_for_attempt(
        &self,
        assignment_id: AssignmentId,
        expected_attempt_id: AttemptId,
        no_progress_before: chrono::DateTime<Utc>,
    ) -> TaskStoreFuture<'_, NonproductiveRecovery> {
        Box::pin(async move {
            let result = self
                .recover_nonproductive_assignment_impl(
                    assignment_id,
                    no_progress_before,
                    RecoveryTarget::Stalled(expected_attempt_id),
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
        let result = self
            .recover_nonproductive_assignment_impl(
                assignment_id,
                no_progress_before,
                RecoveryTarget::Unstarted { owner },
            )
            .await;
        if matches!(&result, Ok(NonproductiveRecovery::Recovered { .. })) { self.notify_wake_waiters(); }
        result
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
