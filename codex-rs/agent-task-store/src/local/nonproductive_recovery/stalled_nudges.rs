//! Owns the single nudge reservation of a stalled worker.

use super::super::*;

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
