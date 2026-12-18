//! Retain terminal outcomes until the parent acknowledges delivery.
use super::*;

const PENDING_TERMINAL_OUTCOME_PAGE_SIZE: i64 = 64;

#[derive(Debug)]
pub struct PendingTerminalOutcome {
    pub binding: AgentTaskBinding,
    pub turn_id: String,
    pub status_json: String,
    pub event_json: String,
}

impl LocalAgentTaskStore {
    pub async fn retain_terminal_outcome(
        &self,
        binding: crate::AgentTaskBinding,
        turn_id: String,
        status_json: String,
        event_json: String,
    ) -> StoreResult<bool> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let current = load_current_attempt_tx(&mut tx, binding.assignment_id).await?;
        let assignment = load_assignment_tx(&mut tx, binding.assignment_id).await?;
        if current.attempt_id != binding.attempt_id
            || assignment.root_session_id != binding.root_session_id
        {
            return Ok(false);
        }
        let existing = sqlx::query(
            "SELECT binding_json, status_json, event_json FROM pending_terminal_outcomes WHERE attempt_id = ? AND turn_id = ?",
        )
        .bind(binding.attempt_id.to_string())
        .bind(&turn_id)
        .fetch_optional(&mut *tx)
        .await?;
        let encoded = encode(&binding)?;
        let prior_binding = sqlx::query_scalar::<_, String>(
            "SELECT binding_json FROM pending_terminal_outcomes WHERE attempt_id = ? LIMIT 1",
        ).bind(binding.attempt_id.to_string()).fetch_optional(&mut *tx).await?;
        if let Some(prior) = prior_binding {
            let mut prior: AgentTaskBinding = decode(&prior)?;
            prior.updated_at = binding.updated_at;
            prior.bound_at = binding.bound_at;
            if prior != binding {
                return Err(StoreError::CorruptData("terminal outcome binding changed across turns".into()));
            }
        }
        if let Some(existing) = existing {
            let mut prior: AgentTaskBinding = decode(&existing.get::<String, _>("binding_json"))?;
            prior.updated_at = binding.updated_at;
            prior.bound_at = binding.bound_at;
            if prior != binding
                || existing.get::<String, _>("status_json") != status_json
                || existing.get::<String, _>("event_json") != event_json
            {
                return Err(StoreError::CorruptData(
                    "terminal outcome identity has a conflicting binding or payload".into(),
                ));
            }
        }
        sqlx::query("INSERT INTO pending_terminal_outcomes (attempt_id, assignment_id, binding_json, turn_id, status_json, event_json) VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT(attempt_id, turn_id) DO NOTHING")
            .bind(binding.attempt_id.to_string()).bind(binding.assignment_id.to_string())
            .bind(encoded).bind(turn_id).bind(status_json).bind(event_json).execute(&mut *tx).await?;
        tx.commit().await?;
        Ok(true)
    }

    /// Close expired operation evidence for the exact retained terminal owner,
    /// without replacing that terminal's outcome with a recovery abandonment.
    pub async fn settle_retained_terminal_validation_calls(
        &self,
        assignment_id: AssignmentId,
        attempt_id: AttemptId,
        turn_id: &str,
    ) -> StoreResult<bool> {
        let mut transaction = self.pool.begin().await?;
        lock_assignment_tx(&mut transaction, assignment_id).await?;
        let attempt = load_current_attempt_tx(&mut transaction, assignment_id).await?;
        if attempt.attempt_id != attempt_id || attempt.state != AttemptState::Active {
            return Err(StoreError::AttemptNotActive(attempt_id));
        }
        if !retained_terminal_exists_tx(&mut transaction, attempt_id, Some(turn_id)).await? {
            return Err(StoreError::CorruptData("terminal validation settlement has no retained event".into()));
        }
        load_assignment_tx(&mut transaction, assignment_id).await?;
        let now = comparison_now();
        if active_validation_leases_tx(&mut transaction, attempt_id, now).await? != 0 {
            transaction.commit().await?;
            return Ok(false);
        }
        cancel_expired_validation_leases_tx(&mut transaction, attempt_id, now).await?;
        transaction.commit().await?;
        Ok(true)
    }

    /// Collect a single snapshot of all pending outcomes for explicit callers.
    /// Startup recovery uses the paged methods instead.
    pub async fn pending_terminal_outcomes(
        &self,
        root: &str,
    ) -> StoreResult<Vec<StoreResult<PendingTerminalOutcome>>> {
        let rows = sqlx::query(
            "SELECT p.* FROM pending_terminal_outcomes p
             JOIN assignments a USING (assignment_id)
             WHERE a.root_session_id = ? AND p.acknowledged = 0
               AND CASE WHEN json_valid(a.body_json) THEN json_extract(a.body_json, '$.assignment_record_version') = ? ELSE 0 END
               AND NOT EXISTS (
                   SELECT 1 FROM pending_terminal_outcomes newer
                   WHERE newer.attempt_id = p.attempt_id AND newer.sequence > p.sequence
               )
             ORDER BY p.sequence",
        )
        .bind(root)
        .bind(ASSIGNMENT_RECORD_VERSION)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .iter()
            .map(|row| Self::decode_pending_terminal_outcome(row, root))
            .collect())
    }

    /// Bound a recovery pass even if other processes keep retaining outcomes.
    /// The sequence is an AUTOINCREMENT primary key shared across all roots.
    pub async fn terminal_outcome_high_water(&self) -> StoreResult<Option<i64>> {
        Ok(sqlx::query_scalar("SELECT MAX(sequence) FROM pending_terminal_outcomes")
            .fetch_one(&self.pool)
            .await?)
    }

    /// Read one live page for a root. Acknowledgement and supersession are
    /// evaluated at each read; a newer row past the horizon still supersedes
    /// an older row. Preserve the raw sequence even if its payload is invalid.
    pub async fn pending_terminal_outcome_page(
        &self,
        root: &str,
        after_sequence: i64,
        through_sequence: i64,
    ) -> StoreResult<Vec<(i64, StoreResult<PendingTerminalOutcome>)>> {
        let rows = sqlx::query(
            "SELECT p.* FROM pending_terminal_outcomes p
             JOIN assignments a USING (assignment_id)
             WHERE a.root_session_id = ? AND p.acknowledged = 0
               AND CASE WHEN json_valid(a.body_json) THEN json_extract(a.body_json, '$.assignment_record_version') = ? ELSE 0 END
               AND p.sequence > ? AND p.sequence <= ?
               AND NOT EXISTS (
                   SELECT 1 FROM pending_terminal_outcomes newer
                   WHERE newer.attempt_id = p.attempt_id AND newer.sequence > p.sequence
               )
             ORDER BY p.sequence
             LIMIT ?",
        )
        .bind(root)
        .bind(ASSIGNMENT_RECORD_VERSION)
        .bind(after_sequence)
        .bind(through_sequence)
        .bind(PENDING_TERMINAL_OUTCOME_PAGE_SIZE)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| {
                let sequence = row.get::<i64, _>("sequence");
                (sequence, Self::decode_pending_terminal_outcome(&row, root))
            })
            .collect())
    }

    fn decode_pending_terminal_outcome(
        row: &sqlx::sqlite::SqliteRow,
        root: &str,
    ) -> StoreResult<PendingTerminalOutcome> {
        let binding: AgentTaskBinding = decode(row.try_get::<&str, _>("binding_json")?)?;
        if binding.root_session_id != root
            || binding.assignment_id.to_string() != row.try_get::<&str, _>("assignment_id")?
            || binding.attempt_id.to_string() != row.try_get::<&str, _>("attempt_id")?
        {
            return Err(StoreError::CorruptData(
                "pending terminal binding identity mismatch".into(),
            ));
        }
        Ok(PendingTerminalOutcome {
            binding,
            turn_id: row.try_get("turn_id")?,
            status_json: row.try_get("status_json")?,
            event_json: row.try_get("event_json")?,
        })
    }

    pub async fn acknowledge_terminal_outcome(&self, attempt: AttemptId, turn_id: &str) -> StoreResult<()> {
        sqlx::query(
            "UPDATE pending_terminal_outcomes SET acknowledged = 1 WHERE attempt_id = ? AND turn_id = ?
             AND EXISTS (SELECT 1 FROM assignments a WHERE a.assignment_id = pending_terminal_outcomes.assignment_id
                         AND CASE WHEN json_valid(a.body_json) THEN json_extract(a.body_json, '$.assignment_record_version') = ? ELSE 0 END)",
        )
            .bind(attempt.to_string())
            .bind(turn_id)
            .bind(ASSIGNMENT_RECORD_VERSION)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Agent path of an attempt whose newest retained terminal outcome is not yet
    /// acknowledged: its completion forwarder committed durable completion but has
    /// not confirmed result-mail delivery to the parent.
    pub async fn undelivered_terminal_outcome_agent_path(
        &self,
        attempt: AttemptId,
    ) -> StoreResult<Option<String>> {
        let row = sqlx::query(
            "SELECT binding_json, acknowledged FROM pending_terminal_outcomes WHERE attempt_id = ? ORDER BY sequence DESC LIMIT 1",
        )
        .bind(attempt.to_string())
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        if row.get::<i64, _>("acknowledged") != 0 {
            return Ok(None);
        }
        decode::<AgentTaskBinding>(&row.get::<String, _>("binding_json"))
            .map(|binding| Some(binding.agent_path))
    }

    /// Agent path of an attempt whose terminal outcome mail reached its parent.
    pub async fn delivered_terminal_outcome_agent_path(
        &self,
        attempt: AttemptId,
    ) -> StoreResult<Option<String>> {
        let binding = sqlx::query_scalar::<_, String>(
            "SELECT binding_json FROM pending_terminal_outcomes WHERE attempt_id = ? AND acknowledged = 1 LIMIT 1",
        )
        .bind(attempt.to_string())
        .fetch_optional(&self.pool)
        .await?;
        binding
            .map(|binding| decode::<AgentTaskBinding>(&binding).map(|binding| binding.agent_path))
            .transpose()
    }

    pub async fn has_retained_terminal_outcome(&self, attempt_id: AttemptId) -> StoreResult<bool> {
        self.has_retained_terminal_dispatch(attempt_id, None).await
    }

    pub async fn has_retained_terminal_dispatch(
        &self,
        attempt_id: AttemptId,
        turn_id: Option<&str>,
    ) -> StoreResult<bool> {
        Ok(sqlx::query_scalar::<_, i64>(
            "SELECT EXISTS(SELECT 1 FROM pending_terminal_outcomes
             WHERE attempt_id = ? AND (? IS NULL OR turn_id = ?))",
        )
        .bind(attempt_id.to_string())
        .bind(turn_id)
        .bind(turn_id)
        .fetch_one(&self.pool)
        .await?
            != 0)
    }
}

pub(super) async fn retained_terminal_exists_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt_id: AttemptId,
    turn_id: Option<&str>,
) -> StoreResult<bool> {
    Ok(sqlx::query_scalar::<_, i64>(
        "SELECT EXISTS(SELECT 1 FROM pending_terminal_outcomes
         WHERE attempt_id = ? AND (? IS NULL OR turn_id = ?))",
    )
    .bind(attempt_id.to_string())
    .bind(turn_id)
    .bind(turn_id)
    .fetch_one(&mut **transaction)
    .await?
        != 0)
}
