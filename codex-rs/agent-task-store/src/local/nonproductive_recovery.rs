//! Recover attempts whose launch was lost before a worker was bound to them.
mod launch_bindings;

use super::*;
use crate::NonproductiveRecovery;
use launch_bindings::delete_provisional_binding_tx;

impl LocalAgentTaskStore {
    async fn recover_unstarted_assignment_impl(
        &self,
        assignment_id: AssignmentId,
        no_progress_before: chrono::DateTime<Utc>,
        owner: Option<String>,
    ) -> StoreResult<NonproductiveRecovery> {
        let mut transaction = self.pool.begin().await?;
        lock_assignment_tx(&mut transaction, assignment_id).await?;
        let assignment = load_assignment_tx(&mut transaction, assignment_id).await?;
        let attempt = load_current_attempt_tx(&mut transaction, assignment_id).await?;
        let eligible: i64 = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM agent_task_bindings WHERE assignment_id = ? AND attempt_id = ? AND thread_id IS NULL AND launch_owner IS ?)")
            .bind(assignment_id.to_string()).bind(attempt.attempt_id.to_string())
            .bind(&owner).fetch_one(&mut *transaction).await?;
        if eligible == 0 {
            return Ok(NonproductiveRecovery::NotEligible);
        }
        if attempt.state != AttemptState::Active || attempt.sealed_at.is_some() {
            transaction.commit().await?;
            return Ok(NonproductiveRecovery::NotEligible);
        }
        // Retention takes the same SQLite write lock. Recheck here, not only
        // in the in-process coordinator, and respect even acknowledged rows.
        if retained_terminal_exists_tx(&mut transaction, attempt.attempt_id).await? {
            transaction.commit().await?;
            return Ok(NonproductiveRecovery::NotEligible);
        }
        let workspace_id = assignment_workspace_id_tx(&mut transaction, assignment_id).await?;
        let now = comparison_now();
        let idle_seconds = now.signed_duration_since(no_progress_before).num_seconds().max(0);
        let idle = sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS(
                SELECT 1 FROM workspace_actors
                WHERE workspace_id = ? AND actor_id = ? AND attempt_id = ? AND state <> ?
                  AND julianday(json_extract(last_progress_at, '$'))
                      <= julianday(json_extract(?, '$'))
             )",
        )
        .bind(&workspace_id)
        .bind(task_actor_id(attempt.attempt_id))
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
        let mut receipt = receipts::abandoned_receipt(
            &assignment,
            &attempt,
            format!("assignment abandoned after {idle_seconds} seconds without meaningful progress"),
            now,
        );
        receipts::insert_receipt_tx(&mut transaction, &assignment, &mut receipt).await?;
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
        )
        .await?;

        delete_provisional_binding_tx(
            &mut transaction,
            assignment_id,
            attempt.attempt_id,
            owner.as_deref(),
        )
        .await?;

        transaction.commit().await?;
        Ok(NonproductiveRecovery::Recovered(Box::new(receipt)))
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
            .recover_unstarted_assignment_impl(assignment_id, no_progress_before, owner)
            .await;
        if matches!(&result, Ok(NonproductiveRecovery::Recovered(_))) { self.notify_wake_waiters(); }
        result
    }

}
