//! Read task snapshots, authorization, evaluation workspaces, and exact attempts.
use super::*;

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
        let mut transaction = self.pool.begin().await?;
        let mut assignment = load_assignment_tx(&mut transaction, assignment_id).await?;
        let current_attempt = load_current_attempt_tx(&mut transaction, assignment_id).await?;
        let receipt = load_receipt_tx(&mut transaction, &current_attempt).await?
            .map(|(receipt, _)| receipt);
        let gate_rows =
            sqlx::query("SELECT body_json FROM gates WHERE assignment_id = ? ORDER BY kind")
                .bind(assignment_id.to_string())
                .fetch_all(&mut *transaction)
                .await?;
        let mut gates: Vec<AgentGate> = gate_rows
            .into_iter()
            .map(|row| decode(row.get::<String, _>("body_json").as_str()))
            .collect::<StoreResult<Vec<_>>>()?;
        // Sealed verdicts authorize exactly the attempt recorded in history.
        // This also fails closed for corrections persisted by older runtimes.
        for gate in &mut gates {
            if GateKind::ATTEMPT_SCOPED.contains(&gate.kind)
                && gate.status.is_sealed() {
                let verdict = sqlx::query_scalar::<_, String>(
                    "SELECT body_json FROM gate_verdicts WHERE attempt_id = ? AND kind = ?",
                )
                .bind(current_attempt.attempt_id.to_string())
                .bind(encode(&gate.kind)?)
                .fetch_optional(&mut *transaction)
                .await?;
                if verdict.as_deref().map(decode::<AgentGate>).transpose()?.as_ref() != Some(&*gate) {
                    gate.status = GateStatus::Pending;
                    gate.sealed_at = None;
                    gate.reason = "current attempt has no matching gate verdict".into();
                }
            }
        }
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
            actions.push("resolve pending gates before completion".to_string());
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
        if receipt.as_ref().is_some_and(|receipt| receipt.status.is_success()) {
            if applicable_receipt.is_none() {
                actions.push("historical receipt did not retain the original assignment contract; reconcile its requirements with current evidence".into());
            } else if let Some(index) = criterion_assessments.iter().position(|assessment| !assessment.satisfied) {
                actions.push(format!(
                    "criterion evidence is not applicable; inspect /task/criterion_assessments/{index} and any other unsatisfied assessments before consuming this result",
                ));
            }
        }
        if !dependency_blockers.is_empty() {
            actions.push("prerequisite authority is unavailable or changed; recover dependency_blockers before consuming this result or create a replacement assignment against current prerequisites".into());
        }
        let next_required_action = (!actions.is_empty()).then(|| actions.join("; "));
        let stale_reason = (!dependency_blockers.is_empty())
            .then(|| "dependency authority no longer matches admission".to_string());
        transaction.commit().await?;
        hydrate_task_capsule(&self.pool, &self.coordination_root, &mut assignment).await?;
        Ok(AgentTask {
            assignment,
            dependency_admissions,
            dependency_blockers,
            current_attempt,
            gates,
            receipt,
            validation_calls,
            criterion_assessments,
            workspace_status: WorkspaceTaskStatus {
                last_progress_at,
                lease_state,
                pending_gates,
                stale_reason,
                next_required_action,
                nudge_sent_at,
            },
            observations,
        })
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

    /// Resolve an existing evaluation workspace without exposing another task's history.
    /// Root-session and repository-lineage authority are checked before returning its path.
    pub async fn evaluation_target_workspace(
        &self,
        caller_repo_root: &Path,
        root_session_id: &str,
        target_id: AssignmentId,
    ) -> StoreResult<PathBuf> {
        let caller = repository_identity_async(caller_repo_root).await?;
        let mut transaction = self.pool.begin().await?;
        let target = load_assignment_tx(&mut transaction, target_id).await?;
        if target.root_session_id != root_session_id || target.repository_id != caller.id {
            return Err(StoreError::RepositoryMismatch(target_id));
        }
        let root = sqlx::query_scalar::<_, String>(
            "SELECT canonical_root FROM assignment_repositories WHERE assignment_id = ?",
        )
        .bind(target_id.to_string())
        .fetch_optional(&mut *transaction)
        .await?
        .ok_or(StoreError::RepositoryBindingMissing(target_id))?;
        transaction.commit().await?;
        // Never hold a SQLite connection while waiting on the filesystem/Git.
        let actual = repository_identity_async(Path::new(&root)).await?;
        if actual.id != target.repository_id || actual.workspace_id != target.workspace_id {
            return Err(StoreError::RepositoryMismatch(target_id));
        }
        Ok(actual.canonical_root)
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
        let mut tx = self.pool.begin().await?;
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
