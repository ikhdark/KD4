//! Admit assignments, resolve workspace identity, and plan overlapping scopes.
mod scope_overlap;
mod workspace_rows;

use super::*;
use scope_overlap::selective_admission_tx;
use workspace_rows::ensure_task_workspace_tx;

impl LocalAgentTaskStore {
    async fn create_assignment_with_admission_impl(
        &self,
        repo_root: &Path,
        draft: AssignmentDraft,
        launch: (String, String, String),
    ) -> StoreResult<AdmittedAssignment> {
        let root = repo_root.to_path_buf();
        let (repository, mut assignment, scope_case) = tokio::task::spawn_blocking(move || {
            let repository = repository_identity(&root)?;
            let assignment = draft.normalize(&root)?;
            // Observed before the admission transaction, which must not wait on the filesystem.
            let scope_case =
                CandidateScopeCase::observe(&root, &assignment.read_scope, &assignment.write_scope);
            Ok::<_, StoreError>((repository, assignment, scope_case))
        })
        .await
        .map_err(|error| {
            StoreError::CorruptData(format!("assignment normalization task failed: {error}"))
        })??;
        if assignment.repository_id != repository.id {
            return Err(StoreError::InvalidScope(
                "repository root changed while the assignment was normalized".to_string(),
            ));
        }
        assignment.workspace_id = repository.workspace_id.clone();
        let attempt = Attempt {
            attempt_id: AttemptId::new(),
            assignment_id: assignment.assignment_id,
            ordinal: 0,
            amendment: None,
            state: AttemptState::Active,
            created_at: Utc::now(),
            sealed_at: None,
        };
        let source_sensitive = !assignment.dependencies.is_empty();
        source_sensitive_write(|eager| {
            Box::pin(self.publish_assignment(
                &repository, assignment.clone(), &attempt, &scope_case,
                launch.clone(), eager || !source_sensitive,
            ))
        }).await
    }

    async fn publish_assignment(
        &self,
        repository: &RepositoryIdentity,
        mut assignment: Assignment,
        attempt: &Attempt,
        scope_case: &CandidateScopeCase,
        launch: (String, String, String),
        eager: bool,
    ) -> StoreResult<AdmittedAssignment> {
        let mut transaction = self.pool.begin_with(
            if eager { "BEGIN IMMEDIATE" } else { "BEGIN DEFERRED" }
        ).await?;
        if eager {
            ensure_task_workspace_tx(&mut transaction, repository).await?;
        }
        let dependency_admissions = match validate_dependencies_tx(
            &mut transaction,
            assignment.assignment_id,
            Some(&assignment.repository_id),
            &assignment.dependencies,
            &mut false,
        )
        .await
        {
            Ok(admissions) => admissions,
            Err(error) => {
                // A dependency refusal certifies no admission only after the
                // workspace metadata transaction has actually rolled back.
                transaction.rollback().await?;
                return Err(error);
            }
        };
        if !eager {
            ensure_task_workspace_tx(&mut transaction, repository).await
                .map_err(source_promotion_error)?;
        }
        let (overlaps, integration_plan) =
            selective_admission_tx(&mut transaction, &assignment, scope_case).await?;
        assignment.integration_plan = integration_plan;
        // Retain the admission-time overlap count in the same durable body so terminal
        // usage metrics can attribute duplicated repository discovery after the
        // transient admission summary is gone.
        assignment.benign_read_overlap_count = overlaps.benign_read_overlap_count;
        sqlx::query(
            "INSERT INTO assignments (assignment_id, root_session_id, body_json, created_at) VALUES (?, ?, ?, ?)",
        )
        .bind(assignment.assignment_id.to_string())
        .bind(&assignment.root_session_id)
        .bind(encode(&StoredAssignment {
            assignment_record_version: ASSIGNMENT_RECORD_VERSION,
            assignment: &assignment,
        })?)
        .bind(encode(&assignment.created_at)?)
        .execute(&mut *transaction)
        .await?;
        sqlx::query("INSERT INTO assignment_repositories (assignment_id, repository_id, canonical_root, bound_at, workspace_id) VALUES (?, ?, ?, ?, ?)")
            .bind(assignment.assignment_id.to_string())
            .bind(&repository.id)
            .bind(&repository.canonical_path)
            .bind(encode(&assignment.created_at)?)
            .bind(&repository.workspace_id)
            .execute(&mut *transaction)
            .await?;
        insert_attempt(&mut transaction, attempt).await?;
        for dependency in &dependency_admissions {
            sqlx::query("INSERT INTO dependency_admissions (assignment_id, dependency_id, body_json) VALUES (?, ?, ?)")
                .bind(assignment.assignment_id.to_string()).bind(dependency.assignment_id.to_string())
                .bind(encode(dependency)?).execute(&mut *transaction).await?;
        }
        let (agent_path, task_name, owner) = launch;
        if agent_path.trim().is_empty() || task_name.trim().is_empty() {
            return Err(StoreError::InvalidAssignment(
                "launch path and name cannot be empty".into(),
            ));
        }
        // A durable owner the in-memory registry no longer reserves (an
        // unavailable cold child, or a launch whose cleanup failed) is the
        // caller's name conflict, not a storage failure. UNIQUE stays the guard.
        let bound = sqlx::query_scalar::<_, String>(
            "SELECT assignment_id FROM agent_task_bindings WHERE root_session_id = ? AND agent_path = ?",
        )
        .bind(&assignment.root_session_id)
        .bind(&agent_path)
        .fetch_optional(&mut *transaction)
        .await?;
        if let Some(bound) = bound {
            return Err(StoreError::InvalidAssignment(format!(
                "task name `{task_name}` (agent path {agent_path}) is already bound to assignment {bound} in this root session; choose a different task name"
            )));
        }
        // None is the unstarted phase; binding the actual thread precedes input.
        sqlx::query("INSERT INTO agent_task_bindings (assignment_id, attempt_id, root_session_id, agent_path, task_name, thread_id, bound_at, updated_at, launch_owner) VALUES (?, ?, ?, ?, ?, NULL, ?, ?, ?)")
            .bind(assignment.assignment_id.to_string()).bind(attempt.attempt_id.to_string())
            .bind(&assignment.root_session_id).bind(agent_path).bind(task_name)
            .bind(encode(&attempt.created_at)?).bind(encode(&attempt.created_at)?)
            .bind(owner)
            .execute(&mut *transaction).await?;
        sqlx::query(
            "INSERT INTO workspace_actors (
                workspace_id, actor_id, root_session_id, kind, assignment_id, attempt_id,
                state, last_progress_at, lease_expires_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&repository.workspace_id)
        .bind(format!("attempt:{}", attempt.attempt_id))
        .bind(&assignment.root_session_id)
        .bind(encode(&crate::WorkspaceActorKind::Typed)?)
        .bind(assignment.assignment_id.to_string())
        .bind(attempt.attempt_id.to_string())
        .bind(WorkspaceActorState::Active.as_str())
        .bind(encode(&attempt.created_at)?)
        .bind(encode(
            &(attempt.created_at
                + chrono::Duration::seconds(crate::DEFAULT_WORKSPACE_LEASE_SECONDS)),
        )?)
        .execute(&mut *transaction)
        .await?;
        append_observation_tx(
            &mut transaction,
            &assignment,
            attempt.attempt_id,
            ObservationKind::Accepted,
            format!(
                "typed assignment admitted; integration={integration_plan:?}; benign_read_overlap={}",
                overlaps.benign_read_overlap_count
            ),
            None,
        )
        .await?;
        transaction.commit().await?;
        Ok(AdmittedAssignment {
            assignment,
            attempt: attempt.clone(),
            dependency_admissions,
            overlaps,
            integration_plan,
        })
    }

    pub fn create_admitted_assignment_for_agent<'a>(
        &'a self,
        repo_root: &'a Path,
        draft: AssignmentDraft,
        agent_path: String,
        task_name: String,
        owner: String,
    ) -> TaskStoreFuture<'a, AdmittedAssignment> {
        Box::pin(async move {
            let result = self
                .create_assignment_with_admission_impl(
                    repo_root,
                    draft,
                    (agent_path, task_name, owner),
                )
                .await;
            if result.is_ok() {
                self.notify_wake_waiters();
            }
            result
        })
    }
}
