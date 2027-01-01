//! Apply root-authorized corrections and abandonment to the current attempt.
use super::*;

const CORRECTION_NEEDS_NEW_VERDICT: &str = "correction attempt requires a new current-attempt verdict";

impl LocalAgentTaskStore {
    async fn amend_agent_task_impl(
        &self,
        actor: TaskActor,
        assignment_id: AssignmentId,
        amendment: AttemptAmendment,
    ) -> StoreResult<(Attempt, Option<AgentTaskBinding>)> {
        actor.require_root()?;
        source_sensitive_write(|eager| {
            Box::pin(self.publish_amendment(
                &actor, assignment_id, amendment.clone(), eager,
            ))
        }).await
    }

    async fn publish_amendment(
        &self,
        actor: &TaskActor,
        assignment_id: AssignmentId,
        mut amendment: AttemptAmendment,
        eager: bool,
    ) -> StoreResult<(Attempt, Option<AgentTaskBinding>)> {
        let mut transaction = self.pool.begin_with(
            if eager { "BEGIN IMMEDIATE" } else { "BEGIN DEFERRED" }
        ).await?;
        if eager {
            lock_assignment_tx(&mut transaction, assignment_id).await?;
        }
        let assignment = load_assignment_tx(&mut transaction, assignment_id).await?;
        actor.require_root_for(&assignment.root_session_id)?;
        amendment.preserve_assignment_contract(&assignment)?;
        let current = load_current_attempt_tx(&mut transaction, assignment_id).await?;
        let review = gates::load_current_gates_tx(&mut transaction, assignment_id, &current).await?
            .iter()
            .find(|gate| gate.kind == GateKind::Review)
            .map(|gate| gate.status);
        assignment.require_correctable(&current, review)?;
        relations::require_no_successor_tx(&mut transaction, &assignment, &current).await?;
        amendment.source_manifest = if !assignment.write_scope.is_empty() {
            let root: String = sqlx::query_scalar("SELECT canonical_root FROM assignment_repositories WHERE assignment_id = ?")
                .bind(assignment_id.to_string()).fetch_one(&mut *transaction).await?;
            Some(crate::write_contract::capture_assignment_write_manifest(root.into(), &assignment).await?)
        } else { None };
        if !eager {
            lock_assignment_tx(&mut transaction, assignment_id).await.map_err(source_promotion_error)?;
        }
        let next = Attempt {
            attempt_id: AttemptId::new(),
            assignment_id,
            ordinal: current
                .ordinal
                .checked_add(1)
                .ok_or(StoreError::AmendmentLimitReached(assignment_id))?,
            amendment: Some(amendment),
            state: AttemptState::Active,
            created_at: Utc::now(),
            sealed_at: None,
        };
        insert_attempt(&mut transaction, &next).await?;
        let binding_attempt = sqlx::query_scalar::<_, String>(
            "SELECT attempt_id FROM agent_task_bindings WHERE assignment_id = ?",
        )
        .bind(assignment_id.to_string())
        .fetch_optional(&mut *transaction)
        .await?;
        if let Some(binding_attempt) = binding_attempt {
            if binding_attempt != current.attempt_id.to_string() {
                return Err(StoreError::CorruptData(format!(
                    "assignment {assignment_id} binding does not reference current attempt {}",
                    current.attempt_id
                )));
            }
            let binding_updated = sqlx::query(
                "UPDATE agent_task_bindings SET attempt_id = ?, updated_at = ? WHERE assignment_id = ? AND attempt_id = ?",
            )
            .bind(next.attempt_id.to_string())
            .bind(encode(&next.created_at)?)
            .bind(assignment_id.to_string())
            .bind(current.attempt_id.to_string())
            .execute(&mut *transaction)
            .await?;
            if binding_updated.rows_affected() != 1 {
                return Err(StoreError::CorruptData(format!(
                    "assignment {assignment_id} binding changed during amendment"
                )));
            }
        }
        move_actor_to_attempt_tx(&mut transaction, current.attempt_id, &next).await?;
        let gate_now = Utc::now();
        for &kind in GateKind::ALL {
            let correction_gate = AgentGate {
                assignment_id,
                kind,
                status: GateStatus::Pending,
                sealed_receipt_attempt_id: None,
                reason: CORRECTION_NEEDS_NEW_VERDICT.to_string(),
                waiver_reason: None,
                updated_at: gate_now,
                sealed_at: None,
            };
            gates::upsert_gate_tx(&mut transaction, next.attempt_id, &correction_gate).await?;
        }
        append_observation_tx(
            &mut transaction,
            &assignment,
            next.attempt_id,
            ObservationKind::Accepted,
            "single correction attempt accepted".to_string(),
        )
        .await?;
        // Read the committed binding inside the same transaction. No fallible
        // database work may be required to publish a successful amendment.
        let binding = sqlx::query("SELECT assignment_id, attempt_id, root_session_id, agent_path, task_name, thread_id, bound_at, updated_at FROM agent_task_bindings WHERE assignment_id = ?")
            .bind(assignment_id.to_string())
            .fetch_optional(&mut *transaction)
            .await?
            .map(|row| binding_from_row(&row))
            .transpose()?;
        transaction.commit().await?;
        Ok((next, binding))
    }

    async fn abandon_agent_task_impl(
        &self,
        actor: TaskActor,
        assignment_id: AssignmentId,
        expected_attempt_id: Option<AttemptId>,
        reason: String,
    ) -> StoreResult<AgentReceipt> {
        actor.require_root()?;
        crate::model::validate_nonempty("abandonment reason", &reason)?;
        let mut transaction = self.pool.begin().await?;
        lock_assignment_tx(&mut transaction, assignment_id).await?;
        let assignment = load_assignment_tx(&mut transaction, assignment_id).await?;
        actor.require_root_for(&assignment.root_session_id)?;
        let attempt = load_current_attempt_tx(&mut transaction, assignment_id).await?;
        if let Some(expected_attempt_id) = expected_attempt_id
            && attempt.attempt_id != expected_attempt_id
        {
            return Err(StoreError::AttemptNotActive(expected_attempt_id));
        }
        if attempt.state.is_terminal() || attempt.sealed_at.is_some() {
            return Err(StoreError::AttemptSealed(attempt.attempt_id));
        }
        let mut receipt = receipts::abandoned_receipt(&assignment, &attempt, reason, Utc::now());
        receipts::seal_active_receipt_tx(&mut transaction, &assignment, &mut receipt).await?;
        finish_task_actor(&mut transaction, assignment_id).await?;
        append_observation_tx(
            &mut transaction,
            &assignment,
            attempt.attempt_id,
            ObservationKind::Abandoned,
            "agent task abandoned by root".to_string(),
        )
        .await?;

        transaction.commit().await?;
        Ok(receipt)
    }

    pub fn amend_agent_task_with_binding(
        &self,
        actor: TaskActor,
        assignment_id: AssignmentId,
        amendment: AttemptAmendment,
    ) -> TaskStoreFuture<'_, (Attempt, Option<AgentTaskBinding>)> {
        Box::pin(async move {
            let result = self
                .amend_agent_task_impl(actor, assignment_id, amendment)
                .await;
            if result.is_ok() {
                self.notify_wake_waiters();
            }
            result
        })
    }

    pub fn abandon_agent_task_checked(
        &self,
        actor: TaskActor,
        assignment_id: AssignmentId,
        expected_attempt_id: Option<AttemptId>,
        reason: String,
    ) -> TaskStoreFuture<'_, AgentReceipt> {
        Box::pin(async move {
            let result = self
                .abandon_agent_task_impl(actor, assignment_id, expected_attempt_id, reason)
                .await;
            if result.is_ok() {
                self.notify_wake_waiters();
            }
            result
        })
    }
}
