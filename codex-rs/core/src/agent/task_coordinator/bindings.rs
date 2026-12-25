use super::*;
use codex_agent_task_store::AgentTaskAuthorization;
use codex_agent_task_store::AgentTaskBindingDraft;
use codex_agent_task_store::Attempt;
use codex_agent_task_store::AttemptAmendment;
use codex_protocol::protocol::SessionSource;
use tokio_util::sync::CancellationToken;
use codex_agent_task_store::AgentTaskBinding;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AttemptId;
use std::collections::HashMap;
use std::sync::Arc;
use super::AssignmentUpdate;
use tracing::warn;

const TURN_WITHOUT_ACTIVE_ATTEMPT: &str =
    "has no active bound attempt; recover its retained receipt with agent_task/get, or explicitly admit new work before requesting another turn";

impl TypedFollowupAttempt {
    // The store lookup is scoped by assignment. A live path alone cannot
    // authorize an earlier turn after its attempt has been replaced.
    fn is_active(self, current: &Attempt) -> bool {
        current.attempt_id == self.attempt_id && current.state == AttemptState::Active
    }
}

impl AgentTaskCoordinator {
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serialize durable binding writes and their cache publication"
    )]
    pub(crate) async fn bind_agent_task(
        &self,
        draft: AgentTaskBindingDraft,
    ) -> StoreResult<AgentTaskBinding> {
        self.get_agent_task_authorization(draft.assignment_id).await?;
        let update = self.assignment_update(draft.assignment_id);
        let _guard = update.lock().await;
        let binding = self.required_store()?.bind_agent_task(draft).await?;
        self.remember_binding(binding.clone());
        self.set_task_metric_active(binding.assignment_id, binding.attempt_id, true);
        Ok(binding)
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serialize amendment commit and binding cache publication"
    )]
    pub(crate) async fn amend_agent_task(
        &self,
        assignment_id: AssignmentId,
        amendment: AttemptAmendment,
    ) -> StoreResult<Attempt> {
        let update = self.assignment_update(assignment_id);
        let _guard = update.lock().await;
        let (attempt, binding) = self
            .required_store()?
            .amend_agent_task_with_binding(self.root_actor()?, assignment_id, amendment)
            .await?;
        self.start_attempt_writes(attempt.attempt_id);
        self.advance_task_metric_attempt(assignment_id, attempt.attempt_id);
        if let Some(binding) = binding {
            self.remember_binding(binding);
        } else {
            self.forget_binding(assignment_id);
        }
        Ok(attempt)
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serialize durable binding removal and cache invalidation"
    )]
    pub(crate) async fn remove_agent_task_binding(
        &self,
        assignment_id: AssignmentId,
        attempt_id: AttemptId,
    ) -> StoreResult<bool> {
        let update = self.assignment_update(assignment_id);
        let _guard = update.lock().await;
        let terminal_attempt = self
            .binding_for_assignment(assignment_id)
            .map(|binding| binding.attempt_id);
        let removed = self
            .required_store()?
            .remove_agent_task_binding_checked(self.root_actor()?, assignment_id, attempt_id)
            .await?;
        // Even an already-absent binding requires this exact attempt to be sealed.
        self.forget_attempt_writes(attempt_id);
        if let Some(attempt) = terminal_attempt {
            self.mark_attempt_terminal(assignment_id, attempt);
        }
        self.forget_binding(assignment_id);
        Ok(removed)
    }

    /// Resolve authority against the attempt captured at turn entry, never a
    /// correction attempt rebound while this turn's calls are still in flight.
    pub(crate) fn binding_for_turn(
        &self,
        turn: &crate::session::turn_context::TurnContext,
    ) -> Option<AgentTaskBinding> {
        // A turn cannot borrow the path's current binding instead of its
        // exact admitted attempt, including during terminal publication.
        turn.agent_task_binding.get().cloned().flatten()
    }

    pub(crate) fn binding_for_source(
        &self,
        session_source: &SessionSource,
    ) -> Option<AgentTaskBinding> {
        session_source
            .get_agent_path()
            .and_then(|path| self.binding_for_agent_path(&path))
    }

    pub(crate) async fn heartbeat_typed_actor_binding(
        &self,
        binding: &AgentTaskBinding,
        progress: bool,
    ) -> StoreResult<bool> {
        self.heartbeat_typed_actor_binding_inner(binding, progress, true).await
    }

    pub(crate) async fn heartbeat_typed_actor_binding_if_due(
        &self,
        binding: &AgentTaskBinding,
        progress: bool,
    ) -> StoreResult<bool> {
        self.heartbeat_typed_actor_binding_inner(binding, progress, false).await
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Single-flight renewal per actor so concurrent callers share one receipt"
    )]
    async fn heartbeat_typed_actor_binding_inner(
        &self,
        binding: &AgentTaskBinding,
        progress: bool,
        force: bool,
    ) -> StoreResult<bool> {
        let slot = Arc::clone(self.heartbeat_receipts.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(binding.assignment_id).or_default());
        // Share successful renewals per exact actor, not a root-wide I/O lock.
        let mut receipt = slot.lock().await;
        if !force && receipt.as_ref().is_some_and(|prior|
            prior.attempt_id == binding.attempt_id && prior.thread_id == binding.thread_id
                && (!progress || prior.progress)
                && prior.renewed_at.elapsed() < std::time::Duration::from_secs(30))
        {
            return Ok(true);
        }
        let result = self.required_store()?
            .heartbeat_typed_workspace_actor(binding.clone(), progress).await;
        *receipt = matches!(&result, Ok(true)).then(|| TypedActorHeartbeatReceipt {
            attempt_id: binding.attempt_id,
            thread_id: binding.thread_id.clone(),
            renewed_at: tokio::time::Instant::now(),
            progress,
        });
        result
    }

    pub(crate) fn binding_for_agent_path(
        &self,
        agent_path: &AgentPath,
    ) -> Option<AgentTaskBinding> {
        self.bindings
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .by_agent_path
            .get(agent_path.as_str())
            .cloned()
    }

    pub(crate) fn binding_for_assignment(
        &self,
        assignment_id: AssignmentId,
    ) -> Option<AgentTaskBinding> {
        self.bindings
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .by_assignment
            .get(&assignment_id)
            .cloned()
    }

    pub(crate) fn bindings_for_recovery(&self) -> Vec<AgentTaskBinding> {
        self.bindings
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .by_assignment
            .values()
            .cloned()
            .collect()
    }

    pub(crate) fn bindings_for_threads(
        &self,
        threads: &[ThreadId],
    ) -> Vec<(ThreadId, AgentTaskBinding)> {
        let threads = threads.iter().map(|&id| (id.to_string(), id)).collect::<HashMap<_, _>>();
        self.bindings
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .by_assignment
            .values()
            .filter_map(|binding| {
                let id = threads.get(binding.thread_id.as_ref()?)?;
                Some((*id, binding.clone()))
            })
            .collect()
    }

    /// Qualify the original receiver and attempt, never the path's successor.
    /// The returned lease excludes local amendments while the owner publishes
    /// the mailbox, the turn reservation, or the model-visible history item.
    pub(crate) async fn lock_active_typed_followup(
        &self,
        attempt: TypedFollowupAttempt,
        agent_path: &AgentPath,
        thread_id: ThreadId,
    ) -> StoreResult<Option<ActiveTypedFollowup>> {
        let update = self.assignment_update(attempt.assignment_id);
        let guard = Arc::clone(update.slot())
            .lock_owned()
            .await;
        let thread_id = thread_id.to_string();
        let Some(binding) = self.binding_for_agent_path(agent_path).filter(|binding| {
            attempt.matches(binding) && binding.thread_id.as_deref() == Some(thread_id.as_str())
        }) else {
            return Ok(None);
        };
        let authorization = self.get_agent_task_authorization(attempt.assignment_id).await?;
        if !attempt.is_active(&authorization.current_attempt) {
            return Ok(None);
        }
        Ok(Some(ActiveTypedFollowup { binding, _guard: guard, _update: update }))
    }

    pub(crate) async fn get_agent_task_authorization(
        &self,
        assignment_id: AssignmentId,
    ) -> StoreResult<AgentTaskAuthorization> {
        let authorization = self
            .required_store()?
            .get_agent_task_authorization(assignment_id)
            .await?;
        self.require_root_scope(&authorization.root_session_id)?;
        Ok(authorization)
    }

    pub(crate) async fn get_agent_task_binding(
        &self,
        assignment_id: AssignmentId,
    ) -> StoreResult<Option<AgentTaskBinding>> {
        if let Some(binding) = self.binding_for_assignment(assignment_id) {
            return Ok(Some(binding));
        }

        self.refresh_binding(assignment_id).await
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serialize durable binding reads and cache publication against updates"
    )]
    pub(crate) async fn refresh_binding(
        &self,
        assignment_id: AssignmentId,
    ) -> StoreResult<Option<AgentTaskBinding>> {
        let update = self.assignment_update(assignment_id);
        let _guard = update.lock().await;
        let binding = self
            .required_store()?
            .get_agent_task_binding(assignment_id)
            .await?;
        if let Some(binding) = &binding {
            self.require_root_scope(&binding.root_session_id)?;
            self.remember_binding(binding.clone());
        } else {
            self.forget_binding(assignment_id);
        }
        Ok(binding)
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serialize follow-up qualification against durable binding changes"
    )]
    pub(crate) async fn prepare_bound_agent_turn(
        &self,
        turn: &crate::session::turn_context::TurnContext,
        thread_id: ThreadId,
        cancellation_token: &CancellationToken,
    ) -> StoreResult<()> {
        let codex_protocol::protocol::SessionSource::SubAgent(
            codex_protocol::protocol::SubAgentSource::ThreadSpawn { agent_path, .. },
        ) = &turn.session_source
        else {
            turn.agent_task_binding.get_or_init(|| None);
            return Ok(());
        };
        let agent_path = agent_path.as_ref().ok_or_else(|| {
            StoreError::InvalidAssignment("delegated thread has no agent path".into())
        })?;
        let thread_id_text = thread_id.to_string();
        let current_binding = || self.binding_for_agent_path(agent_path).filter(|binding| {
            binding.thread_id.as_deref() == Some(thread_id_text.as_str())
        });
        let captured = turn.agent_task_binding.get();
        let mut candidate = captured.cloned().unwrap_or_else(current_binding);
        let (store, binding, attempt) = loop {
            if cancellation_token.is_cancelled() {
                return Ok(()); // The worker reports an interrupted turn.
            }
            let Some(mut binding) = candidate else {
                return Err(StoreError::InvalidAssignment(format!(
                    "delegated thread {thread_id} has no current task binding for {agent_path}"
                )));
            };
            let update = self.assignment_update(binding.assignment_id);
            let _guard = update.lock().await;
            if cancellation_token.is_cancelled() {
                return Ok(());
            }
            if captured.is_none() {
                // The uncaptured path can change during acquisition. Resolve it
                // again without borrowing a replacement's assignment slot.
                let latest = current_binding();
                match latest {
                    Some(latest) if latest.assignment_id == binding.assignment_id => {
                        binding = latest;
                    }
                    changed => {
                        candidate = changed;
                        continue;
                    }
                }
            }

            let store = self.required_store()?;
            let authorization = store.get_agent_task_authorization(binding.assignment_id).await?;
            if cancellation_token.is_cancelled() {
                return Ok(());
            }
            self.require_root_scope(&authorization.root_session_id)?;
            let attempt = TypedFollowupAttempt {
                assignment_id: binding.assignment_id,
                attempt_id: binding.attempt_id,
            };
            let active = attempt.is_active(&authorization.current_attempt);
            if captured.is_some()
                && (!active || !current_binding().is_some_and(|current| attempt.matches(&current)))
            {
                // The exact wake was superseded before sampling. Recover
                // unrecorded mail through the existing finalizer.
                cancellation_token.cancel();
                return Ok(());
            }
            if !active {
                return Err(StoreError::InvalidAssignment(format!(
                    "assignment {} {TURN_WITHOUT_ACTIVE_ATTEMPT}",
                    binding.assignment_id
                )));
            }
            turn.agent_task_binding.get_or_init(|| Some(binding.clone()));
            turn.extension_data.get_or_init(|| attempt);
            self.register_task_usage(thread_id, turn, &binding);
            break (store, binding, attempt);
        };

        if !self.has_task_metric_runtime(binding.assignment_id) {
            match store.get_agent_task(binding.assignment_id, Some(0)).await {
                Ok(task) if attempt.is_active(&task.current_attempt) => {
                    // Restore telemetry outside the mutation's I/O section,
                    // then recheck the exact assignment before publishing it.
                    let update = self.assignment_update(binding.assignment_id);
                    let _guard = update.lock().await;
                    if current_binding().is_some_and(|current| attempt.matches(&current)) {
                        self.activate_task_metric_attempt(&task, /*restored_active_attempt*/ true);
                    }
                }
                Ok(_) => {}
                Err(error) => warn!(target: "codex_core::agent::task_coordinator", ?error, assignment_id = %binding.assignment_id,
                    "admitted agent turn is bound but task metrics could not be restored"),
            }
        }
        Ok(())
    }

    pub(super) fn remember_binding(&self, binding: AgentTaskBinding) {
        let mut bindings = self
            .bindings
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(previous) = bindings.by_assignment.remove(&binding.assignment_id) {
            bindings.by_agent_path.remove(&previous.agent_path);
            if previous.attempt_id != binding.attempt_id {
                bindings.attempt_writes.remove(&previous.attempt_id);
            }
            if previous.attempt_id != binding.attempt_id || previous.thread_id != binding.thread_id {
                bindings.pending_terminal_dispatches.remove(&previous.attempt_id);
            }
        }
        if let Some(previous) = bindings.by_agent_path.remove(&binding.agent_path) {
            bindings.by_assignment.remove(&previous.assignment_id);
            bindings.pending_terminal_dispatches.remove(&previous.attempt_id);
        }
        bindings
            .by_agent_path
            .insert(binding.agent_path.clone(), binding.clone());
        bindings
            .by_assignment
            .insert(binding.assignment_id, binding);
    }

    pub(super) fn forget_binding(&self, assignment_id: AssignmentId) {
        self.heartbeat_receipts.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner).remove(&assignment_id);
        let mut bindings = self
            .bindings
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(binding) = bindings.by_assignment.remove(&assignment_id) else {
            return;
        };
        bindings.pending_terminal_dispatches.remove(&binding.attempt_id);
        if bindings
            .by_agent_path
            .get(&binding.agent_path)
            .is_some_and(|candidate| candidate.assignment_id == assignment_id)
        {
            bindings.by_agent_path.remove(&binding.agent_path);
        }
    }
}

/// Host-only identity of the typed attempt that authorized a follow-up.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub(crate) struct TypedFollowupAttempt {
    pub(crate) assignment_id: AssignmentId,
    pub(crate) attempt_id: AttemptId,
}

impl TypedFollowupAttempt {
    pub(crate) fn matches(self, binding: &AgentTaskBinding) -> bool {
        self.assignment_id == binding.assignment_id && self.attempt_id == binding.attempt_id
    }
}

pub(crate) struct ActiveTypedFollowup {
    pub(crate) binding: AgentTaskBinding,
    // Drop the guard before releasing the indexed slot owner.
    _guard: tokio::sync::OwnedMutexGuard<()>,
    _update: AssignmentUpdate,
}
