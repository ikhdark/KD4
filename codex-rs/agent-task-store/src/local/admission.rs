//! Admit assignments, resolve workspace identity, and plan overlapping scopes.
use super::*;
use crate::ReadWriteDependency;
use crate::RepoScope;
use crate::TaskOverlapKind;
use crate::scope::ScopeCaseSemantics;

impl LocalAgentTaskStore {
    async fn create_assignment_impl(
        &self,
        repo_root: &Path,
        draft: AssignmentDraft,
    ) -> StoreResult<(Assignment, Attempt)> {
        let admitted = self
            .create_assignment_with_admission_impl(repo_root, draft, false, None)
            .await?;
        Ok((admitted.assignment, admitted.attempt))
    }

    async fn create_assignment_with_admission_impl(
        &self,
        repo_root: &Path,
        draft: AssignmentDraft,
        selective: bool,
        launch: Option<(String, String, String)>,
    ) -> StoreResult<AdmittedAssignment> {
        let root = repo_root.to_path_buf();
        let (repository, mut assignment, scope_case) = tokio::task::spawn_blocking(move || {
            let repository = repository_identity(&root)?;
            let assignment = draft.normalize(&root)?;
            // Observed before the admission transaction, which must not wait on the filesystem.
            let scope_case = if selective {
                CandidateScopeCase::observe(&root, &assignment.read_scope, &assignment.write_scope)
            } else {
                CandidateScopeCase::default()
            };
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
                selective, launch.clone(), eager || !source_sensitive,
            ))
        }).await
    }

    #[expect(clippy::too_many_arguments, reason = "retry receives one immutable admission and its original invocation parameters")]
    async fn publish_assignment(
        &self,
        repository: &RepositoryIdentity,
        mut assignment: Assignment,
        attempt: &Attempt,
        scope_case: &CandidateScopeCase,
        selective: bool,
        launch: Option<(String, String, String)>,
        eager: bool,
    ) -> StoreResult<AdmittedAssignment> {
        let mut transaction = self.pool.begin_with(
            if eager { "BEGIN IMMEDIATE" } else { "BEGIN DEFERRED" }
        ).await?;
        if eager {
            ensure_task_workspace_tx(&mut transaction, repository).await?;
        }
        let judged_targets = judged_dependency_targets(&assignment);
        for &target in judged_targets {
            // The evaluation handoff can only expose a same-root result.
            let target = load_assignment_tx(&mut transaction, target).await?;
            if target.root_session_id != assignment.root_session_id {
                transaction.rollback().await?;
                return Err(StoreError::RootSessionMismatch {
                    expected: assignment.root_session_id.clone(),
                    requested: target.root_session_id,
                });
            }
        }
        let dependency_admissions = match validate_dependencies_tx(
            &mut transaction,
            assignment.assignment_id,
            Some(&assignment.repository_id),
            &assignment.dependencies,
            judged_targets,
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
        let (overlaps, integration_plan) = if selective {
            selective_admission_tx(
                &mut transaction,
                &assignment,
                scope_case,
            )
            .await?
        } else {
            (
                AdmissionOverlapSummary::default(),
                IntegrationPlan::SingleWriter,
            )
        };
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
        if let Some((agent_path, task_name, owner)) = launch {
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
        }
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
            if selective {
                format!(
                    "typed assignment admitted; integration={integration_plan:?}; benign_read_overlap={}",
                    overlaps.benign_read_overlap_count
                )
            } else {
                "typed assignment accepted".to_string()
            },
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

    pub fn create_assignment<'a>(
        &'a self,
        repo_root: &'a Path,
        draft: AssignmentDraft,
    ) -> TaskStoreFuture<'a, (Assignment, Attempt)> {
        Box::pin(async move {
            let result = self.create_assignment_impl(repo_root, draft).await;
            if result.is_ok() {
                self.notify_wake_waiters();
            }
            result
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
                    true,
                    Some((agent_path, task_name, owner)),
                )
                .await;
            if result.is_ok() {
                self.notify_wake_waiters();
            }
            result
        })
    }

    pub fn create_admitted_assignment<'a>(
        &'a self,
        repo_root: &'a Path,
        draft: AssignmentDraft,
    ) -> TaskStoreFuture<'a, AdmittedAssignment> {
        Box::pin(async move {
            let result = self
                .create_assignment_with_admission_impl(
                    repo_root,
                    draft,
                    true,
                    None,
                )
                .await;
            if result.is_ok() {
                self.notify_wake_waiters();
            }
            result
        })
    }
}

/// Marks a workspace row whose canonical-root claim was moved aside. The original
/// root follows the row's own workspace ID, so the marker stays unique and recoverable.
const RETIRED_FOLDED_ROOT_PREFIX: &str = "retired-folded-identity:";

// Compatibility metadata for durable task identities, not a workspace scanner.
async fn ensure_task_workspace_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    repository: &RepositoryIdentity,
) -> StoreResult<()> {
    let now = Utc::now();
    // Rows written before exact identities hold this root under its case-folded
    // ID, and `canonical_root` is UNIQUE, so the exact row could never be added:
    // every admission in that checkout failed. Move only that historical claim
    // aside; the row and everything referencing its ID stay intact, unmerged.
    let holder = sqlx::query_scalar::<_, String>(
        "SELECT workspace_id FROM workspace_repositories
         WHERE canonical_root = ? AND workspace_id <> ?",
    )
    .bind(&repository.canonical_path)
    .bind(&repository.workspace_id)
    .fetch_optional(&mut **transaction)
    .await?;
    if let Some(holder) = holder {
        if !crate::scope::is_legacy_workspace_id(&repository.canonical_root, &holder) {
            return Err(StoreError::CorruptData(format!(
                "workspace root {} is already bound to another workspace identity",
                repository.canonical_path
            )));
        }
        let retired = sqlx::query(
            "UPDATE workspace_repositories SET canonical_root = ?
             WHERE workspace_id = ? AND canonical_root = ?",
        )
        .bind(format!(
            "{RETIRED_FOLDED_ROOT_PREFIX}{holder}:{}",
            repository.canonical_path
        ))
        .bind(&holder)
        .bind(&repository.canonical_path)
        .execute(&mut **transaction)
        .await?;
        if retired.rows_affected() != 1 {
            return Err(StoreError::CorruptData(
                "legacy workspace root changed during retirement".to_string(),
            ));
        }
        tracing::info!(
            target: LOCAL_TRACE_TARGET,
            legacy_workspace_id = %holder,
            root = %repository.canonical_path,
            "retired a case-folded legacy workspace root claim; its history is retained"
        );
    }
    sqlx::query(
        "INSERT INTO workspace_repositories (
            workspace_id, repository_id, canonical_root, updated_at
         ) VALUES (?, ?, ?, ?)
         ON CONFLICT(workspace_id) DO NOTHING",
    )
    .bind(&repository.workspace_id)
    .bind(&repository.id)
    .bind(&repository.canonical_path)
    .bind(encode(&now)?)
    .execute(&mut **transaction)
    .await?;
    let row = sqlx::query(
        "SELECT repository_id, canonical_root FROM workspace_repositories WHERE workspace_id = ?",
    )
    .bind(&repository.workspace_id)
    .fetch_one(&mut **transaction)
    .await?;
    let stored_repository_id = row.get::<String, _>("repository_id");
    if !crate::scope::filesystem_paths_equal(
        &row.get::<String, _>("canonical_root"),
        &repository.canonical_path,
    ) {
        return Err(StoreError::CorruptData(
            "workspace identity resolved to a different repository root".to_string(),
        ));
    }
    if stored_repository_id != repository.id {
        if stored_repository_id != repository.workspace_id {
            return Err(StoreError::CorruptData(
                "workspace identity resolved to a different repository lineage".to_string(),
            ));
        }
        let updated = sqlx::query(
            "UPDATE workspace_repositories SET repository_id = ?, updated_at = ?
             WHERE workspace_id = ? AND repository_id = ?",
        )
        .bind(&repository.id)
        .bind(encode(&now)?)
        .bind(&repository.workspace_id)
        .bind(stored_repository_id)
        .execute(&mut **transaction)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(StoreError::CorruptData(
                "legacy workspace lineage changed during upgrade".to_string(),
            ));
        }
    }
    Ok(())
}

// Use the requested scope's pre-observed case rules for every direction, including
// when the requested scope is the reader. Keep one concrete witness per direction.
fn first_scope_overlap<'scope, 'case>(
    existing: &'scope [RepoScope],
    requested: &'scope [RepoScope],
    case: impl Fn(usize) -> &'case [ScopeCaseSemantics],
) -> Option<(&'scope RepoScope, &'scope RepoScope)> {
    for left in existing {
        for (index, right) in requested.iter().enumerate() {
            if scopes_overlap_observed(left, right, case(index)) {
                return Some((left, right));
            }
        }
    }
    None
}

async fn selective_admission_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment: &Assignment,
    scope_case: &CandidateScopeCase,
) -> StoreResult<(AdmissionOverlapSummary, IntegrationPlan)> {
    // Admission and integration planning concern this root's team only.
    // Other sessions in the checkout do not constrain spawning.
    let observed = tracing::enabled!(target: "codex_storage_runtime", tracing::Level::TRACE)
        .then(std::time::Instant::now);
    let rows = sqlx::query(
        "SELECT assignments.body_json, repositories.workspace_id AS bound_workspace_id,
                attempts.attempt_id, attempts.amendment_json,
                bindings.task_name, bindings.agent_path, bindings.thread_id
         FROM assignments
         JOIN assignment_repositories repositories USING (assignment_id)
         JOIN attempts ON attempts.assignment_id = assignments.assignment_id
         LEFT JOIN agent_task_bindings bindings ON bindings.assignment_id = assignments.assignment_id
         WHERE repositories.repository_id = ?
           AND assignments.root_session_id = ?
           AND CASE WHEN json_valid(assignments.body_json) THEN json_extract(assignments.body_json, '$.assignment_record_version') = ? ELSE 0 END
           AND attempts.state = ? AND attempts.sealed_at IS NULL
           AND attempts.ordinal = (
               SELECT MAX(current.ordinal)
               FROM attempts current
               WHERE current.assignment_id = assignments.assignment_id
           )
         ORDER BY assignments.assignment_id",
    )
    .bind(&assignment.repository_id)
    .bind(&assignment.root_session_id)
    .bind(ASSIGNMENT_RECORD_VERSION)
    .bind(encode(&AttemptState::Active)?)
    .fetch_all(&mut **transaction)
    .await?;

    if let Some(started) = observed {
        tracing::trace!(target: "codex_storage_runtime", stage = "admission_lookup",
            elapsed_us = started.elapsed().as_micros() as u64, matched_rows = rows.len());
    }

    let mut overlaps = AdmissionOverlapSummary::default();
    let mut integration_plan = IntegrationPlan::SingleWriter;
    let read_case = |index| scope_case.read(index);
    let write_case = |index| scope_case.write(index);
    for row in rows {
        let existing = decode_assignment(row.get::<String, _>("body_json").as_str())?;
        if first_scope_overlap(&existing.read_scope, &assignment.read_scope, read_case).is_some() {
            overlaps.benign_read_overlap_count =
                overlaps.benign_read_overlap_count.saturating_add(1);
        }
        // Only a candidate that writes can conflict with a writer. A read-only
        // candidate's read overlap is measured but does not produce a warning.
        if existing.write_scope.is_empty() || assignment.write_scope.is_empty() {
            continue;
        }
        let write_overlap =
            first_scope_overlap(&existing.write_scope, &assignment.write_scope, write_case);
        let contract_overlap = existing.contract_claims.iter()
            .any(|claim| assignment.contract_claims.contains(claim));
        // Linked worktrees still need integration for competing outputs, but do
        // not share live writes or inputs. Use the authoritative checkout binding.
        if row.get::<String, _>("bound_workspace_id") != assignment.workspace_id {
            if write_overlap.is_some() || contract_overlap {
                integration_plan = IntegrationPlan::RootOwned;
            }
            continue;
        }

        let existing_write_requested_read =
            first_scope_overlap(&existing.write_scope, &assignment.read_scope, read_case)
                .map(|(write, read)| ReadWriteDependency {
                    write_scope: write.clone(),
                    read_scope: read.clone(),
                });
        let requested_write_existing_read =
            first_scope_overlap(&existing.read_scope, &assignment.write_scope, write_case)
                .map(|(read, write)| ReadWriteDependency {
                    write_scope: write.clone(),
                    read_scope: read.clone(),
                });
        // Keep one advisory per active writer, retaining both dependency
        // directions even when a direct write conflict takes precedence.
        let scope_overlap = write_overlap.is_some()
            || existing_write_requested_read.is_some()
            || requested_write_existing_read.is_some();
        let (kind, next_action) = if write_overlap.is_some() {
            (
                TaskOverlapKind::WriteScopeConflict,
                "Run in sequence, split the declared write scopes, or have the root integrate the changes.",
            )
        } else if scope_overlap {
            (
                TaskOverlapKind::ReadWriteDependency,
                "Coordinate the writers and recheck affected inputs after the other writer's changes.",
            )
        } else if contract_overlap {
            (
                TaskOverlapKind::ContractOverlap,
                "Reconcile the shared contract before integrating the changes.",
            )
        } else {
            continue;
        };
        // Advisories assign integration to the root, not a reservation or a launch gate.
        integration_plan = IntegrationPlan::RootOwned;
        let amendment: Option<crate::AttemptAmendment> = row
            .get::<Option<String>, _>("amendment_json")
            .map(|value| decode(&value)).transpose()?.flatten();
        let contract = existing.effective_contract(amendment.as_ref());
        let candidate = assignment.effective_contract(None);
        let normalized = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
        let objective_matches = normalized(&contract.objective) == normalized(&candidate.objective);
        let deliverable_overlap = contract.acceptance_criteria.iter().any(|left|
            candidate.acceptance_criteria.iter().any(|right| normalized(&left.text) == normalized(&right.text)))
            || existing.required_evidence.iter().any(|left|
                assignment.required_evidence.iter().any(|right| normalized(left) == normalized(right)));
        let (existing_write_scope, requested_write_scope) = write_overlap
            .map(|(existing, requested)| (existing.clone(), requested.clone()))
            .unzip();
        overlaps.warnings.push(crate::TaskOverlapWarning {
            assignment_id: existing.assignment_id,
            attempt_id: parse_persisted_id(
                &row.get::<String, _>("attempt_id"),
                "attempts.attempt_id",
            )?,
            task_name: row.get("task_name"),
            agent_path: row.get("agent_path"),
            thread_id: row.get("thread_id"),
            kind,
            objective_matches,
            deliverable_overlap,
            contract_overlap,
            scope_overlap,
            existing_write_scope,
            requested_write_scope,
            existing_write_requested_read,
            requested_write_existing_read,
            next_action,
        });
    }
    Ok((overlaps, integration_plan))
}
