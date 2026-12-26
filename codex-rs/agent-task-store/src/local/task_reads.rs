//! Read task snapshots, authorization, and exact attempts.
mod next_action;

use super::*;
use crate::local::gates::load_current_gates_tx;
use next_action::recommend_next_action;

const RESOLVE_PENDING_GATES: &str = "resolve pending gates before completion";

impl LocalAgentTaskStore {
    async fn get_agent_task_impl(
        &self,
        assignment_id: AssignmentId,
        observation_limit: Option<usize>,
    ) -> StoreResult<AgentTask> {
        let limit = observation_limit.unwrap_or(crate::DEFAULT_OBSERVATION_LIMIT);
        if limit > MAX_OBSERVATION_LIMIT {
            return Err(StoreError::InvalidObservationLimit(limit));
        }
        let transaction = self.pool.begin().await?;
        let (mut task, transaction) = Self::read_task_snapshot(transaction, assignment_id, limit).await?;
        transaction.commit().await?;
        hydrate_task_capsule(&self.pool, &self.coordination_root, &mut task.assignment).await?;
        Ok(task)
    }

    /// Observe the durable current attempt for each open spawn, without loading its receipt,
    /// dependencies or capsule. Missing or unreadable rows do not authorize settlement.
    pub async fn observe_spawn_attempts(
        &self, root: &str, assignments: &[AssignmentId],
    ) -> StoreResult<HashMap<AssignmentId, (AttemptId, AttemptState)>> {
        let rows = sqlx::query(
            "SELECT a.assignment_id, t.attempt_id, t.state, t.sealed_at
             FROM json_each(?) selected
             JOIN assignments a ON a.assignment_id = selected.value
             JOIN attempts t USING (assignment_id)
             WHERE a.root_session_id = ?
               AND CASE WHEN json_valid(a.body_json)
                        THEN json_extract(a.body_json, '$.assignment_record_version') = ? ELSE 0 END
               AND t.ordinal = (SELECT MAX(current.ordinal) FROM attempts current WHERE current.assignment_id = a.assignment_id)",
        )
        .bind(encode(&assignments)?)
        .bind(root)
        .bind(ASSIGNMENT_RECORD_VERSION)
        .fetch_all(&self.pool)
        .await?;
        let mut observed = HashMap::with_capacity(rows.len());
        for row in rows {
            let decode = || {
                let assignment = parse_persisted_id(&row.get::<String, _>("assignment_id"), "attempts.assignment_id")?;
                let attempt = parse_persisted_id(&row.get::<String, _>("attempt_id"), "attempts.attempt_id")?;
                let (state, _) = super::attempt_records::attempt_state_from_row(attempt, &row)?;
                Ok::<_, StoreError>((assignment, (attempt, state)))
            };
            match decode() {
                Ok((assignment, attempt)) => { observed.insert(assignment, attempt); }
                Err(error) => tracing::warn!(target: LOCAL_TRACE_TARGET, %error, "spawn attempt observation unavailable"),
            }
        }
        Ok(observed)
    }

    /// Hold the same source-sensitive snapshot through plan publication.
    /// Settlement consumes the receipt, not the separately hydrated capsule.
    pub async fn guard_spawn_settlement(
        &self, root: &str, assignment_id: AssignmentId, expected: AttemptId,
    ) -> StoreResult<Option<(AgentTask, sqlx::Transaction<'static, sqlx::Sqlite>)>> {
        source_sensitive_write(|eager| Box::pin(async move {
            let tx = self.pool.begin_with(
                if eager { "BEGIN IMMEDIATE" } else { "BEGIN DEFERRED" }
            ).await?;
            let (task, mut tx) = Self::read_task_snapshot(tx, assignment_id, 0).await?;
            if task.assignment.root_session_id != root || task.current_attempt.attempt_id != expected {
                return Ok(None);
            }
            if !eager {
                lock_attempt_tx(&mut tx, expected).await.map_err(source_promotion_error)?;
            }
            Ok(Some((task, tx)))
        })).await
    }

    async fn read_task_snapshot(
        mut transaction: sqlx::Transaction<'static, sqlx::Sqlite>, assignment_id: AssignmentId, limit: usize,
    ) -> StoreResult<(AgentTask, sqlx::Transaction<'static, sqlx::Sqlite>)> {
        let assignment = load_assignment_tx(&mut transaction, assignment_id).await?;
        let current_attempt = load_current_attempt_tx(&mut transaction, assignment_id).await?;
        let receipt = load_receipt_tx(&mut transaction, &current_attempt).await?
            .map(|(receipt, _)| receipt);
        let gates = load_current_gates_tx(&mut transaction, assignment_id, &current_attempt).await?;
        let validation_calls: Vec<ValidationCall> = sqlx::query(
            "SELECT body_json FROM validation_calls WHERE attempt_id = ? ORDER BY julianday(json_extract(recorded_at, '$')), call_id",
        )
        .bind(current_attempt.attempt_id.to_string())
        .fetch_all(&mut *transaction)
        .await?
        .into_iter()
        .map(|row| decode(row.get::<String, _>("body_json").as_str()))
        .collect::<StoreResult<Vec<_>>>()?;
        let mut observations: Vec<RuntimeObservation> = if limit == 0 {
            Vec::new()
        } else {
            let rows = sqlx::query("SELECT body_json FROM observations WHERE assignment_id = ? ORDER BY sequence DESC LIMIT ?")
                .bind(assignment_id.to_string())
                .bind(limit as i64)
                .fetch_all(&mut *transaction)
                .await?;
            rows.into_iter()
                .map(|row| decode(row.get::<String, _>("body_json").as_str()))
                .collect::<StoreResult<Vec<_>>>()?
        };
        observations.reverse();
        // Terminal diagnostics are a status projection, not an optional general
        // history tail. Read the latest origin and its delivery recovery in the
        // same snapshot as the attempt/receipt, including when limit is zero.
        let [delivery_suffix, retention_suffix] = crate::model::DELIVERY_RECOVERY_SUFFIXES;
        let terminal = sqlx::query_scalar::<_, String>(
            "SELECT body_json FROM observations WHERE attempt_id = ? AND kind = ?
             AND json_extract(body_json, '$.call_id') NOT GLOB ('*' || ?)
             AND json_extract(body_json, '$.call_id') NOT GLOB ('*' || ?)
             ORDER BY sequence DESC LIMIT 1",
        )
        .bind(current_attempt.attempt_id.to_string())
        .bind(encode(&ObservationKind::HostCompletion)?)
        .bind(delivery_suffix)
        .bind(retention_suffix)
        .fetch_optional(&mut *transaction)
        .await?
        .map(|body| decode::<RuntimeObservation>(&body))
        .transpose()?;
        if let Some(terminal) = terminal {
            let turn = terminal.call_id.as_deref().unwrap_or_default();
            let delivery = sqlx::query_scalar::<_, String>(
                "SELECT body_json FROM observations WHERE attempt_id = ? AND kind = ?
                 AND json_extract(body_json, '$.call_id') IN (?, ?) ORDER BY sequence DESC LIMIT 1",
            )
            .bind(current_attempt.attempt_id.to_string())
            .bind(encode(&ObservationKind::HostCompletion)?)
            .bind(crate::parent_delivery_origin(turn))
            .bind(format!("{turn}{retention_suffix}"))
            .fetch_optional(&mut *transaction)
            .await?
            .map(|body| decode::<RuntimeObservation>(&body))
            .transpose()?;
            // Keep requested history retrievable, but put the current projection
            // last and include it only once. Consumers select this origin, not
            // arbitrary historical failures in the general tail.
            observations.retain(|observation| {
                observation.event_id != terminal.event_id
                    && delivery
                        .as_ref()
                        .is_none_or(|delivery| observation.event_id != delivery.event_id)
            });
            observations.push(terminal);
            observations.extend(delivery);
        } else {
            // Old clean turns had no terminal marker. Preserve a delivery-only
            // recovery fact without inventing a matching completion assessment.
            let delivery = sqlx::query_scalar::<_, String>(
                "SELECT body_json FROM observations WHERE attempt_id = ? AND kind = ?
                 ORDER BY sequence DESC LIMIT 1",
            )
            .bind(current_attempt.attempt_id.to_string())
            .bind(encode(&ObservationKind::HostCompletion)?)
            .fetch_optional(&mut *transaction)
            .await?
            .map(|body| decode::<RuntimeObservation>(&body))
            .transpose()?;
            if let Some(delivery) = delivery {
                observations.retain(|observation| observation.event_id != delivery.event_id);
                observations.push(delivery);
            }
        }
        let actor_row = sqlx::query(
            "SELECT state, last_progress_at, lease_expires_at, nudge_sent_at FROM workspace_actors
             WHERE workspace_id = ? AND attempt_id = ?",
        )
        .bind(&assignment.workspace_id)
        .bind(current_attempt.attempt_id.to_string())
        .fetch_optional(&mut *transaction)
        .await?;
        let last_progress_at = actor_row
            .as_ref()
            .map(|row| decode(row.get::<String, _>("last_progress_at").as_str()))
            .transpose()?;
        let lease_state = actor_row
            .as_ref()
            .map(|row| {
                let state = row.get::<String, _>("state");
                let expires_at = row
                    .get::<Option<String>, _>("lease_expires_at")
                    .map(|value| decode::<chrono::DateTime<Utc>>(&value))
                    .transpose()?;
                Ok::<Option<crate::LeaseState>, StoreError>(workspace_actor_lease_state(
                    &state,
                    expires_at,
                    Utc::now(),
                ))
            })
            .transpose()?
            .flatten();
        let nudge_sent_at = actor_row
            .as_ref()
            .and_then(|row| row.get::<Option<String>, _>("nudge_sent_at"))
            .map(|value| decode::<chrono::DateTime<Utc>>(&value))
            .transpose()?;
        let pending_gates = gates
            .iter()
            .filter(|gate| gate.status == GateStatus::Pending)
            .map(|gate| gate.kind)
            .collect::<Vec<_>>();
        let mut actions = Vec::new();
        if pending_gates.iter().any(|kind| !kind.is_waivable()) {
            actions.push(RESOLVE_PENDING_GATES.to_string());
        }
        let dependency_admissions = load_dependency_admissions_tx(&mut transaction, assignment_id).await?;
        let dependency_blockers = dependency_authority_blockers_tx(
            &mut transaction, &assignment, &dependency_admissions,
        ).await?;
        let applicable_receipt = receipt.as_ref().filter(|receipt| {
            receipt.supports_current_contract(&assignment, &current_attempt)
        });
        let (criterion_assessments, _) = source_inspection::assess_with_calls_tx(
            &mut transaction, &assignment, &current_attempt,
            applicable_receipt.map_or(&[], |receipt| receipt.criterion_results.as_slice()),
            applicable_receipt.map_or(&[], |receipt| receipt.validation_call_ids.as_slice()), false,
            &validation_calls,
        ).await?;
        let (next_required_action, stale_reason) = recommend_next_action(
            &receipt,
            actions,
            &dependency_blockers,
            applicable_receipt,
            &criterion_assessments,
        );
        let mut task = AgentTask {
            assignment,
            dependency_admissions,
            dependency_blockers,
            current_attempt,
            gates,
            receipt,
            validation_calls,
            criterion_assessments,
            delegation_coverage: None,
            workspace_status: WorkspaceTaskStatus {
                last_progress_at,
                lease_state,
                pending_gates,
                stale_reason,
                next_required_action,
                nudge_sent_at,
            },
            observations,
        };
        task.delegation_coverage = Some(task.assess_delegation());
        Ok((task, transaction))
    }

    async fn get_agent_task_authorization_impl(
        &self,
        assignment_id: AssignmentId,
    ) -> StoreResult<AgentTaskAuthorization> {
        let row = sqlx::query(
            r#"
SELECT
    assignments.body_json AS assignment_body_json,
    assignments.root_session_id AS assignment_root_session_id,
    assignment_repositories.repository_id,
    assignment_repositories.workspace_id,
    assignment_repositories.canonical_root AS repo_root,
    attempts.attempt_id,
    attempts.assignment_id,
    attempts.ordinal,
    attempts.amendment_json,
    attempts.state,
    attempts.created_at,
    attempts.sealed_at
FROM assignments
JOIN assignment_repositories USING (assignment_id)
LEFT JOIN attempts USING (assignment_id)
WHERE assignments.assignment_id = ?
ORDER BY attempts.ordinal DESC
LIMIT 1
            "#,
        )
        .bind(assignment_id.to_string())
        .fetch_optional(&self.pool)
        .await?
        .ok_or(StoreError::AssignmentNotFound(assignment_id))?;
        let assignment = decode_assignment(row.get::<String, _>("assignment_body_json").as_str())?;
        let assignment = reconcile_assignment_binding(
            assignment,
            assignment_id,
            row.get::<String, _>("assignment_root_session_id").as_str(),
            row.get("repository_id"),
            row.get("workspace_id"),
        )?;
        let attempt_id = row
            .get::<Option<String>, _>("attempt_id")
            .ok_or_else(|| missing_current_attempt(assignment_id))?;
        let attempt_id = parse_persisted_id(&attempt_id, "attempts.attempt_id")?;

        Ok(AgentTaskAuthorization {
            root_session_id: assignment.root_session_id.clone(),
            assignment,
            repo_root: row.get("repo_root"),
            current_attempt: attempt_from_row(attempt_id, &row)?,
        })
    }

    pub fn get_agent_task(
        &self,
        assignment_id: AssignmentId,
        observation_limit: Option<usize>,
    ) -> TaskStoreFuture<'_, AgentTask> {
        Box::pin(async move {
            self.get_agent_task_impl(assignment_id, observation_limit)
                .await
        })
    }

    pub fn get_agent_task_authorization(
        &self,
        assignment_id: AssignmentId,
    ) -> TaskStoreFuture<'_, AgentTaskAuthorization> {
        Box::pin(async move { self.get_agent_task_authorization_impl(assignment_id).await })
    }

    /// Read an exact attempt, including after a follow-up or correction. The
    /// existing relational seal validator remains the receipt authority.
    pub async fn get_agent_attempt(
        &self,
        assignment_id: AssignmentId,
        attempt_id: AttemptId,
    ) -> StoreResult<(Attempt, Option<AgentReceipt>)> {
        self.read_exact_attempt(assignment_id, attempt_id, None).await
    }

    /// Authorize tool-facing historical reads without consulting the successor.
    pub async fn get_agent_attempt_in_root(
        &self,
        root: &str,
        assignment_id: AssignmentId,
        attempt_id: AttemptId,
    ) -> StoreResult<(Attempt, Option<AgentReceipt>)> {
        self.read_exact_attempt(assignment_id, attempt_id, Some(root)).await
    }

    async fn read_exact_attempt(
        &self,
        assignment_id: AssignmentId,
        attempt_id: AttemptId,
        root: Option<&str>,
    ) -> StoreResult<(Attempt, Option<AgentReceipt>)> {
        let mut tx = self.pool.begin().await?;
        if let Some(root) = root {
            let assignment = load_assignment_tx(&mut tx, assignment_id).await?;
            TaskActor::RootSession(root.to_owned()).require_root_for(&assignment.root_session_id)?;
        }
        let attempt = load_attempt_tx(&mut tx, attempt_id).await?;
        if attempt.assignment_id != assignment_id {
            return Err(StoreError::InvalidAssignment("attempt belongs to a different assignment".into()));
        }
        let receipt = load_receipt_tx(&mut tx, &attempt).await?.map(|(receipt, _)| receipt);
        tx.commit().await?;
        Ok((attempt, receipt))
    }
}

fn workspace_actor_lease_state(
    state: &str,
    lease_expires_at: Option<chrono::DateTime<Utc>>,
    now: chrono::DateTime<Utc>,
) -> Option<crate::LeaseState> {
    if state != WorkspaceActorState::Active.as_str() {
        return Some(crate::LeaseState::Released);
    }
    Some(match lease_expires_at {
        Some(expires_at) if expires_at >= now => crate::LeaseState::Active,
        _ => crate::LeaseState::Expired,
    })
}
