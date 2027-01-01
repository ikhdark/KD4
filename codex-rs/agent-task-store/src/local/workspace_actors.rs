//! Owns the workspace actor row: its lease, its progress clock, its terminal state.

use chrono::Utc;

use crate::AgentTaskBinding;
use crate::Assignment;
use crate::AssignmentId;
use crate::Attempt;
use crate::AttemptId;
use crate::AttemptState;
use crate::StoreResult;
use super::LocalAgentTaskStore;
use super::TaskStoreFuture;
use super::assignment_records::ASSIGNMENT_RECORD_VERSION;
use super::assignment_records::assignment_workspace_id_tx;
use super::attempt_records::lock_assignment_tx;
use super::persisted_values::encode;

impl LocalAgentTaskStore {
    async fn heartbeat_typed_workspace_actor_impl(
        &self,
        binding: AgentTaskBinding,
        progress: bool,
    ) -> StoreResult<bool> {
        let Some(thread_id) = binding.thread_id.as_deref().filter(|id| !id.trim().is_empty()) else {
            return Ok(false);
        };
        // Reserve the writer before reading. Upgrading a deferred read snapshot to
        // renew the lease fails with SQLITE_BUSY at once instead of honoring busy_timeout.
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        let workspace_id = sqlx::query_scalar::<_, String>(
            "SELECT workspace_id FROM assignment_repositories WHERE assignment_id = ?",
        )
        .bind(binding.assignment_id.to_string())
        .fetch_optional(&mut *transaction)
        .await?;
        let Some(workspace_id) = workspace_id else {
            return Ok(false);
        };
        let updated = heartbeat_typed_workspace_actor_tx(
            &mut transaction, &workspace_id, thread_id, &binding, progress,
        ).await?;
        if !updated {
            // Preserve missing-attempt and assignment-version errors for stale bindings.
            lock_assignment_tx(&mut transaction, binding.assignment_id).await?;
        }
        transaction.commit().await?;
        Ok(updated)
    }

    /// Renew the bound actor's lease. With `progress`, also record meaningful progress,
    /// which is what defers nonproductive recovery; a lease alone only proves liveness.
    pub fn heartbeat_typed_workspace_actor(
        &self,
        binding: AgentTaskBinding,
        progress: bool,
    ) -> TaskStoreFuture<'_, bool> {
        Box::pin(async move {
            self.heartbeat_typed_workspace_actor_impl(binding, progress)
                .await
        })
    }
}

// Unlike attempts.state, workspace_actors.state is unquoted SQLite text.
#[derive(Clone, Copy)]
pub(super) enum WorkspaceActorState {
    Active,
    Terminal,
}

impl WorkspaceActorState {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Terminal => "terminal",
        }
    }
}

async fn heartbeat_typed_workspace_actor_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    workspace_id: &str,
    thread_id: &str,
    binding: &AgentTaskBinding,
    progress: bool,
) -> StoreResult<bool> {
    let now = Utc::now();
    let lease_expires_at = lease_until(now);
    // Liveness alone renews the lease. Progress also restarts the nonproductive-recovery
    // clock and its one-nudge budget, like a meaningful observation, without a wake event.
    let progress_at = progress.then(|| encode(&now)).transpose()?;
    // BEGIN IMMEDIATE already owns the writer. A successful update proves
    // the current versioned attempt without a separate lock write.
    let updated = sqlx::query(
        "UPDATE workspace_actors
         SET state = ?, lease_expires_at = ?,
             last_progress_at = COALESCE(?, last_progress_at),
             nudge_sent_at = CASE WHEN ? IS NULL THEN nudge_sent_at ELSE NULL END
         WHERE workspace_id = ?
           AND actor_id = ?
           AND root_session_id = ?
           AND kind = ?
           AND assignment_id = ?
           AND attempt_id = ?
           AND state <> ?
           AND EXISTS (
               SELECT 1
               FROM agent_task_bindings bindings
               JOIN attempts ON attempts.attempt_id = bindings.attempt_id
               JOIN assignments ON assignments.assignment_id = bindings.assignment_id
               JOIN assignment_repositories repositories
                 ON repositories.assignment_id = bindings.assignment_id
               WHERE bindings.assignment_id = ?
                 AND bindings.attempt_id = ?
                 AND bindings.root_session_id = ?
                 AND bindings.agent_path = ?
                 AND bindings.task_name = ?
                 AND bindings.thread_id = ?
                 AND attempts.assignment_id = bindings.assignment_id
                 AND attempts.state = ?
                 AND attempts.sealed_at IS NULL
                 AND attempts.ordinal = (
                     SELECT MAX(current.ordinal)
                     FROM attempts current
                     WHERE current.assignment_id = bindings.assignment_id
                 )
                 AND assignments.root_session_id = ?
                 AND repositories.workspace_id = ?
                 AND CASE WHEN json_valid(assignments.body_json)
                          THEN json_extract(assignments.body_json, '$.assignment_record_version') = ?
                          ELSE 0 END
           )",
    )
    .bind(WorkspaceActorState::Active.as_str())
    .bind(encode(&lease_expires_at)?)
    .bind(&progress_at)
    .bind(&progress_at)
    .bind(workspace_id)
    .bind(task_actor_id(binding.attempt_id))
    .bind(&binding.root_session_id)
    .bind(encode(&crate::WorkspaceActorKind::Typed)?)
    .bind(binding.assignment_id.to_string())
    .bind(binding.attempt_id.to_string())
    .bind(WorkspaceActorState::Terminal.as_str())
    .bind(binding.assignment_id.to_string())
    .bind(binding.attempt_id.to_string())
    .bind(&binding.root_session_id)
    .bind(&binding.agent_path)
    .bind(&binding.task_name)
    .bind(thread_id)
    .bind(encode(&AttemptState::Active)?)
    .bind(&binding.root_session_id)
    .bind(workspace_id)
    .bind(ASSIGNMENT_RECORD_VERSION)
    .execute(&mut **transaction)
    .await?;
    Ok(updated.rows_affected() == 1)
}

/// Every observed piece of work leases the actor for the same time from that observation.
fn lease_until(observed_at: chrono::DateTime<Utc>) -> chrono::DateTime<Utc> {
    observed_at + chrono::Duration::seconds(crate::DEFAULT_WORKSPACE_LEASE_SECONDS)
}

/// The actor of an attempt, the second half of the primary key. Name it in every lookup:
/// the workspace alone selects each actor that ever worked there.
pub(super) fn task_actor_id(attempt_id: AttemptId) -> String {
    format!("attempt:{attempt_id}")
}

pub(super) async fn admit_task_actor_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    workspace_id: &str,
    assignment: &Assignment,
    attempt: &Attempt,
) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO workspace_actors (
                workspace_id, actor_id, root_session_id, kind, assignment_id, attempt_id,
                state, last_progress_at, lease_expires_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(workspace_id)
    .bind(task_actor_id(attempt.attempt_id))
    .bind(&assignment.root_session_id)
    .bind(encode(&crate::WorkspaceActorKind::Typed)?)
    .bind(assignment.assignment_id.to_string())
    .bind(attempt.attempt_id.to_string())
    .bind(WorkspaceActorState::Active.as_str())
    .bind(encode(&attempt.created_at)?)
    .bind(encode(&lease_until(attempt.created_at))?)
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

/// Hand the actor of a sealed attempt to its correction attempt.
pub(super) async fn move_actor_to_attempt_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    previous: AttemptId,
    next: &Attempt,
) -> StoreResult<()> {
    sqlx::query(
        "UPDATE workspace_actors SET actor_id = ?, attempt_id = ?, state = ?,
             last_progress_at = ?, lease_expires_at = ?, nudge_sent_at = NULL
             WHERE workspace_id = (SELECT workspace_id FROM assignment_repositories WHERE assignment_id = ?)
               AND actor_id = ? AND assignment_id = ? AND attempt_id = ?",
    )
    .bind(task_actor_id(next.attempt_id))
    .bind(next.attempt_id.to_string())
    .bind(WorkspaceActorState::Active.as_str())
    .bind(encode(&next.created_at)?)
    .bind(encode(&lease_until(next.created_at))?)
    .bind(next.assignment_id.to_string())
    .bind(task_actor_id(previous))
    .bind(next.assignment_id.to_string())
    .bind(previous.to_string())
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

/// A successful validation is progress. Unlike other progress it leaves the
/// actor's state alone and never touches a terminal actor.
pub(super) async fn record_actor_validation_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    workspace_id: String,
    attempt_id: AttemptId,
    progress_at: chrono::DateTime<Utc>,
) -> StoreResult<()> {
    sqlx::query(
        "UPDATE workspace_actors
                     SET last_progress_at = ?, nudge_sent_at = NULL, lease_expires_at = ?
                     WHERE workspace_id = ? AND actor_id = ? AND attempt_id = ? AND state <> ?",
    )
    .bind(encode(&progress_at)?)
    .bind(encode(&lease_until(progress_at))?)
    .bind(workspace_id)
    .bind(task_actor_id(attempt_id))
    .bind(attempt_id.to_string())
    .bind(WorkspaceActorState::Terminal.as_str())
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

/// The caller has established that this is the active current attempt.
pub(super) async fn record_actor_progress_tx(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
    attempt_id: AttemptId,
    created_at: chrono::DateTime<Utc>,
) -> StoreResult<()> {
    let workspace_id = assignment_workspace_id_tx(transaction, assignment_id).await?;
    sqlx::query(
        "UPDATE workspace_actors SET last_progress_at = ?, state = ?,
             nudge_sent_at = NULL, lease_expires_at = ?
         WHERE workspace_id = ? AND actor_id = ? AND attempt_id = ?",
    )
    .bind(encode(&created_at)?)
    .bind(WorkspaceActorState::Active.as_str())
    .bind(encode(&lease_until(created_at))?)
    .bind(workspace_id)
    .bind(task_actor_id(attempt_id))
    .bind(attempt_id.to_string())
    .execute(&mut **transaction)
    .await?;
    Ok(())
}

pub(super) async fn finish_task_actor(
    transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    assignment_id: AssignmentId,
) -> StoreResult<()> {
    sqlx::query(
        "UPDATE workspace_actors SET state = ?, last_progress_at = ?,
         lease_expires_at = NULL
         WHERE workspace_id = (SELECT workspace_id FROM assignment_repositories WHERE assignment_id = ?)
           AND actor_id IN (SELECT 'attempt:' || attempt_id FROM attempts WHERE assignment_id = ?)
           AND assignment_id = ?",
    )
    .bind(WorkspaceActorState::Terminal.as_str())
    .bind(encode(&Utc::now())?)
    .bind(assignment_id.to_string())
    .bind(assignment_id.to_string())
    .bind(assignment_id.to_string())
    .execute(&mut **transaction)
    .await?;
    Ok(())
}
