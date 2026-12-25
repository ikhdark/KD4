//! Record gate decisions, say which attempt they apply to, and settle the affected attempt and workspace actor.
use super::*;

/// SQL form of [`matches_verdict_tx`]: whether gate row `g` is the verdict recorded for
/// attempt row `a`. It compares stored bodies, which one transaction writes to both tables.
macro_rules! gate_matches_verdict_sql {
    () => {
        "EXISTS (
                                SELECT 1 FROM gate_verdicts v WHERE v.attempt_id = a.attempt_id
                                  AND v.assignment_id = g.assignment_id AND v.kind = g.kind
                                  AND v.body_json = g.body_json)"
    };
}
pub(super) use gate_matches_verdict_sql;

pub(super) fn requires_main(gate: &AgentGate) -> bool {
    GateKind::ATTEMPT_SCOPED.contains(&gate.kind) && GateStatus::REJECTED.contains(&gate.status)
}

/// Also fences stored completed attempts from before violated review and
/// verification verdicts triggered the same transition as other rejections.
pub(super) async fn has_negative_verdict_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt_id: AttemptId,
) -> StoreResult<bool> {
    let [review, verification] = GateKind::ATTEMPT_SCOPED;
    let [failed, changes_requested, violated] = GateStatus::REJECTED;
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM gate_verdicts
         WHERE attempt_id = ? AND kind IN (?, ?) AND status IN (?, ?, ?))",
    )
    .bind(attempt_id.to_string())
    .bind(encode(&review)?)
    .bind(encode(&verification)?)
    .bind(encode(&failed)?)
    .bind(encode(&changes_requested)?)
    .bind(encode(&violated)?)
    .fetch_one(&mut **transaction)
    .await?)
}

async fn gate_attempt_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
    expected_attempt_id: AttemptId,
) -> StoreResult<Attempt> {
    let attempt = load_current_attempt_tx(transaction, assignment_id).await?;
    if attempt.attempt_id != expected_attempt_id {
        return Err(StoreError::AttemptNotActive(expected_attempt_id));
    }
    Ok(attempt)
}

impl LocalAgentTaskStore {
    async fn set_agent_gate_impl(
        &self,
        actor: TaskActor,
        assignment_id: AssignmentId,
        expected_attempt_id: AttemptId,
        kind: GateKind,
        status: GateStatus,
        reason: String,
    ) -> StoreResult<AgentGate> {
        crate::model::validate_nonempty("gate reason", &reason)?;
        if status == GateStatus::Waived {
            return Err(StoreError::GateWaiverRequired {
                gate: kind.to_string(),
            });
        }
        actor.require_root()?;
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        lock_assignment_tx(&mut transaction, assignment_id).await?;
        let assignment = load_assignment_tx(&mut transaction, assignment_id).await?;
        actor.require_root_for(&assignment.root_session_id)?;
        let attempt = gate_attempt_tx(&mut transaction, assignment_id, expected_attempt_id).await?;
        if let Some((existing, existing_json)) =
            load_gate_tx(&mut transaction, assignment_id, kind).await?
            && existing.status.is_sealed()
        {
            let current_verdict =
                verdict_body_tx(&mut transaction, attempt.attempt_id, kind).await?;
            // Only a historical attempt-scoped gate may be replaced. Compare the
            // stored bodies directly here; a read projection compares decoded gates.
            if !GateKind::ATTEMPT_SCOPED.contains(&kind)
                || current_verdict.as_deref() == Some(existing_json.as_str())
            {
                return Err(StoreError::GateAlreadySealed { gate: kind.to_string() });
            }
        }
        let now = Utc::now();
        let evidence_epoch = 0;
        let gate = AgentGate {
            assignment_id,
            kind,
            status,
            // Bind by transaction order, not timestamps. A permission granted
            // while the worker is active cannot attest to the eventual receipt.
            sealed_receipt_attempt_id: (status == GateStatus::Passed
                && GateKind::ATTEMPT_SCOPED.contains(&kind)
                && attempt.state == AttemptState::Completed
                && attempt.sealed_at.is_some()).then_some(attempt.attempt_id),
            reason: reason.to_owned(),
            waiver_reason: None,
            evidence_epoch,
            updated_at: now,
            sealed_at: status.is_sealed().then_some(now),
        };
        upsert_gate_tx(&mut transaction, attempt.attempt_id, &gate).await?;
        if attempt.state == AttemptState::Completed && requires_main(&gate) {
            transition_attempt_to_needs_main_tx(&mut transaction, &attempt).await?;
            append_observation_tx(
                &mut transaction,
                &assignment,
                attempt.attempt_id,
                ObservationKind::NeedsMain,
                format!("{kind} gate requires main intervention: {}", gate.reason),
                None,
            )
            .await?;
        }
        finish_successful_task_if_unblocked_tx(&mut transaction, assignment_id).await?;
        append_observation_tx(
            &mut transaction,
            &assignment,
            attempt.attempt_id,
            ObservationKind::GateChanged,
            format!("{kind} gate is {status:?}"),
            None,
        )
        .await?;

        transaction.commit().await?;
        Ok(gate)
    }

    async fn waive_agent_gate_impl(
        &self,
        actor: TaskActor,
        assignment_id: AssignmentId,
        expected_attempt_id: AttemptId,
        kind: GateKind,
        reason: String,
    ) -> StoreResult<AgentGate> {
        actor.require_root()?;
        if !kind.is_waivable() {
            return Err(StoreError::GateNotWaivable {
                gate: kind.to_string(),
            });
        }
        crate::model::validate_nonempty("waiver reason", &reason)?;
        let mut transaction = self.pool.begin().await?;
        lock_assignment_tx(&mut transaction, assignment_id).await?;
        let assignment = load_assignment_tx(&mut transaction, assignment_id).await?;
        actor.require_root_for(&assignment.root_session_id)?;
        let attempt = gate_attempt_tx(&mut transaction, assignment_id, expected_attempt_id).await?;
        let (existing, _) = load_gate_tx(&mut transaction, assignment_id, kind)
            .await?
            .ok_or_else(|| StoreError::GateNotPending {
                gate: kind.to_string(),
            })?;
        if existing.status != GateStatus::Pending {
            return Err(StoreError::GateAlreadySealed {
                gate: kind.to_string(),
            });
        }
        let now = Utc::now();
        let evidence_epoch = 0;
        let gate = AgentGate {
            assignment_id,
            kind,
            status: GateStatus::Waived,
            sealed_receipt_attempt_id: None,
            reason: "root waived soft gate".to_string(),
            waiver_reason: Some(reason),
            evidence_epoch,
            updated_at: now,
            sealed_at: Some(now),
        };
        upsert_gate_tx(&mut transaction, attempt.attempt_id, &gate).await?;
        finish_successful_task_if_unblocked_tx(&mut transaction, assignment_id).await?;
        append_observation_tx(
            &mut transaction,
            &assignment,
            attempt.attempt_id,
            ObservationKind::GateChanged,
            format!("{kind} gate is waived"),
            None,
        )
        .await?;

        transaction.commit().await?;
        Ok(gate)
    }

    pub fn set_agent_gate(
        &self,
        actor: TaskActor,
        assignment_id: AssignmentId,
        expected_attempt_id: AttemptId,
        kind: GateKind,
        status: GateStatus,
        reason: String,
    ) -> TaskStoreFuture<'_, AgentGate> {
        Box::pin(async move {
            let result = self
                .set_agent_gate_impl(
                    actor,
                    assignment_id,
                    expected_attempt_id,
                    kind,
                    status,
                    reason,
                )
                .await;
            if result.is_ok() {
                self.notify_wake_waiters();
            }
            result
        })
    }

    pub fn waive_agent_gate(
        &self,
        actor: TaskActor,
        assignment_id: AssignmentId,
        expected_attempt_id: AttemptId,
        kind: GateKind,
        reason: String,
    ) -> TaskStoreFuture<'_, AgentGate> {
        Box::pin(async move {
            let result = self
                .waive_agent_gate_impl(actor, assignment_id, expected_attempt_id, kind, reason)
                .await;
            if result.is_ok() {
                self.notify_wake_waiters();
            }
            result
        })
    }
}

/// Only the original attempt can be corrected, so its review needs no verdict match.
pub(super) async fn review_requests_changes_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
) -> StoreResult<bool> {
    Ok(sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM gates WHERE assignment_id = ? AND kind = ? AND status = ?",
    )
    .bind(assignment_id.to_string())
    .bind(encode(&GateKind::Review)?)
    .bind(encode(&GateStatus::ChangesRequested)?)
    .fetch_one(&mut **transaction)
    .await?
        != 0)
}

async fn load_gate_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
    kind: GateKind,
) -> StoreResult<Option<(AgentGate, String)>> {
    sqlx::query_scalar::<_, String>(
        "SELECT body_json FROM gates WHERE assignment_id = ? AND kind = ?",
    )
    .bind(assignment_id.to_string())
    .bind(encode(&kind)?)
    .fetch_optional(&mut **transaction)
    .await?
    .map(|body| Ok((decode(&body)?, body)))
    .transpose()
}

pub(super) async fn load_gates_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
) -> StoreResult<Vec<AgentGate>> {
    sqlx::query_scalar::<_, String>("SELECT body_json FROM gates WHERE assignment_id = ? ORDER BY kind")
        .bind(assignment_id.to_string())
        .fetch_all(&mut **transaction)
        .await?
        .into_iter()
        .map(|body| decode(&body))
        .collect()
}

async fn verdict_body_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt_id: AttemptId,
    kind: GateKind,
) -> StoreResult<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT body_json FROM gate_verdicts WHERE attempt_id = ? AND kind = ?",
    )
    .bind(attempt_id.to_string())
    .bind(encode(&kind)?)
    .fetch_optional(&mut **transaction)
    .await?)
}

async fn matches_verdict_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt_id: AttemptId,
    gate: &AgentGate,
) -> StoreResult<bool> {
    let body = verdict_body_tx(transaction, attempt_id, gate.kind).await?;
    Ok(body.as_deref().map(decode::<AgentGate>).transpose()?.as_ref() == Some(gate))
}

/// A pending gate replaces only the current projection. A sealed gate also
/// appends the exact same body to immutable history in this transaction.
pub(super) async fn upsert_gate_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt_id: AttemptId,
    gate: &AgentGate,
) -> StoreResult<()> {
    let assignment_id = gate.assignment_id.to_string();
    let kind = encode(&gate.kind)?;
    let status = encode(&gate.status)?;
    let body = encode(gate)?;
    let updated_at = encode(&gate.updated_at)?;
    let sealed_at = gate.sealed_at.as_ref().map(encode).transpose()?;
    sqlx::query(
        "INSERT INTO gates (assignment_id, kind, status, body_json, updated_at, sealed_at)
         VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT(assignment_id, kind) DO UPDATE SET status = excluded.status,
            body_json = excluded.body_json, updated_at = excluded.updated_at, sealed_at = excluded.sealed_at",
    )
    .bind(&assignment_id)
    .bind(&kind)
    .bind(&status)
    .bind(&body)
    .bind(&updated_at)
    .bind(sealed_at.as_deref())
    .execute(&mut **transaction)
    .await?;
    if gate.status.is_sealed() {
        let sealed_at = sealed_at.ok_or_else(|| {
            StoreError::CorruptData("cannot record an unsealed gate verdict".to_string())
        })?;
        sqlx::query(
            "INSERT INTO gate_verdicts (attempt_id, assignment_id, kind, status, body_json, updated_at, sealed_at)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(attempt_id.to_string())
        .bind(assignment_id)
        .bind(kind)
        .bind(status)
        .bind(body)
        .bind(updated_at)
        .bind(sealed_at)
        .execute(&mut **transaction)
        .await?;
    }
    Ok(())
}

async fn finish_successful_task_if_unblocked_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
) -> StoreResult<()> {
    let current = load_current_attempt_tx(transaction, assignment_id).await?;
    let successful = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM receipts WHERE attempt_id = ? AND status = ?",
    )
    .bind(current.attempt_id.to_string())
    .bind(encode(&AgentStatusClaim::Completed)?)
    .fetch_one(&mut **transaction)
    .await?
        != 0;
    if successful {
        finish_sealed_task_tx(transaction, assignment_id, AttemptState::Completed).await?;
    }
    Ok(())
}

/// End the actor of a sealed attempt, unless a completed one still awaits a
/// gate. Any other state ends it at once, including a completed claim that
/// already had a negative verdict when it was sealed.
pub(super) async fn finish_sealed_task_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
    state: AttemptState,
) -> StoreResult<()> {
    if state != AttemptState::Completed
        || pending_gate_count(transaction, assignment_id).await? == 0
    {
        finish_task_actor(transaction, assignment_id).await?;
    }
    Ok(())
}

const FAILED_VERDICT_NEEDS_COMPLETED_ATTEMPT: &str =
    "a failed review or verification verdict requires a sealed completed attempt";

async fn transition_attempt_to_needs_main_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    attempt: &Attempt,
) -> StoreResult<()> {
    let updated = sqlx::query(
        "UPDATE attempts SET state = ? WHERE attempt_id = ? AND state = ? AND sealed_at IS NOT NULL",
    )
    .bind(encode(&AttemptState::NeedsMain)?)
    .bind(attempt.attempt_id.to_string())
    .bind(encode(&AttemptState::Completed)?)
    .execute(&mut **transaction)
    .await?;
    if updated.rows_affected() != 1 {
        return Err(StoreError::InvalidAssignment(
            FAILED_VERDICT_NEEDS_COMPLETED_ATTEMPT
                .to_string(),
        ));
    }
    finish_task_actor(transaction, attempt.assignment_id).await
}

async fn pending_gate_count(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
) -> StoreResult<i64> {
    let [review, verification] = GateKind::WAIVABLE;
    Ok(sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM gates WHERE assignment_id = ? AND status = ? AND kind NOT IN (?, ?)",
    )
    .bind(assignment_id.to_string())
    .bind(encode(&GateStatus::Pending)?)
    .bind(encode(&review)?)
    .bind(encode(&verification)?)
    .fetch_one(&mut **transaction)
    .await?)
}

/// Gates admitted with a dependency, and those that keep it from being cleared.
pub(super) type DependencyGates = (Vec<AgentGate>, Vec<(GateKind, GateStatus)>);

pub(super) async fn load_dependency_gates_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    dependency: AssignmentId,
    attempt_id: AttemptId,
) -> StoreResult<DependencyGates> {
    let mut blocking_gates = Vec::new();
    let mut accepted_gates = Vec::new();
    for gate in load_gates_tx(transaction, dependency).await? {
        if gate.assignment_id != dependency {
            return Err(StoreError::CorruptData(format!(
                "gate identity does not match dependency {dependency}"
            )));
        }
        if GateKind::ATTEMPT_SCOPED.contains(&gate.kind) {
            // Pending review remains deliberately speculative. Only an
            // explicit verdict bound to the current attempt fences it.
            if requires_main(&gate)
                && matches_verdict_tx(transaction, attempt_id, &gate).await?
            {
                blocking_gates.push((gate.kind, gate.status));
            }
            continue;
        }
        if !matches!(gate.status, GateStatus::Passed | GateStatus::Waived)
        {
            blocking_gates.push((gate.kind, gate.status));
        }
        accepted_gates.push(gate);
    }
    Ok((accepted_gates, blocking_gates))
}

pub(super) async fn load_current_gates_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
    current_attempt: &Attempt,
) -> Result<Vec<AgentGate>, StoreError> {
    let mut gates = load_gates_tx(transaction, assignment_id).await?;
    // Sealed verdicts authorize exactly the attempt recorded in history.
    // This also fails closed for corrections persisted by older runtimes.
    for gate in &mut gates {
        if GateKind::ATTEMPT_SCOPED.contains(&gate.kind)
            && gate.status.is_sealed()
            && !matches_verdict_tx(transaction, current_attempt.attempt_id, gate).await?
        {
            gate.status = GateStatus::Pending;
            gate.sealed_at = None;
            gate.sealed_receipt_attempt_id = None;
            gate.reason = "current attempt has no matching gate verdict".into();
        }
    }
    Ok(gates)
}
