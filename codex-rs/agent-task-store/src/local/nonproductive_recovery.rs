//! Reserve stalled-worker nudges and recover inactive or unstarted attempts.
mod launch_bindings;
mod stalled_nudges;

use super::*;
use crate::NonproductiveRecovery;
use crate::ProductivitySummary;
use launch_bindings::delete_provisional_binding_tx;

enum RecoveryTarget {
    Stalled(AttemptId),
    Unstarted { owner: Option<String> },
}

impl LocalAgentTaskStore {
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

}
