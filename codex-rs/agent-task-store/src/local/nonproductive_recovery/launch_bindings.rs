//! Owns the release of launch bindings whose worker never started.

use super::super::*;

pub(super) async fn delete_provisional_binding_tx(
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
}
