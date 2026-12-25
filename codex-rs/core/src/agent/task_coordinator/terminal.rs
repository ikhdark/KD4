use super::*;
use codex_agent_task_store::AgentReceipt;
use codex_agent_task_store::AgentStatusClaim;
use codex_agent_task_store::CriterionResult;
use codex_agent_task_store::CriterionStatus;
use codex_agent_task_store::NonproductiveRecovery;
use codex_agent_task_store::PendingTerminalOutcome;
use codex_agent_task_store::ReceiptDraft;
use chrono::DateTime;
use chrono::Utc;
use codex_agent_task_store::AgentTaskBinding;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AttemptId;
use codex_protocol::protocol::AgentStatus;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TurnCompletionAssessment;
use std::collections::HashSet;
use std::sync::Arc;
use super::AgentTaskCoordinator;
use tracing::warn;

const SURFACED_RESULT_SUMMARY: &str = "Agent returned a surfaced result.";
const SHUTDOWN_SUMMARY: &str = "Agent shut down before returning a final response.";
const STOPPED_SUMMARY: &str = "Agent stopped without a final response.";
const CRITERION_NOT_REPORTED: &str =
    "No criterion report was submitted; acceptance is unverified. Recorded validation calls remain linked separately.";
const NO_VALID_RECEIPT: &str = "typed agent finished without a valid receipt";

fn unacknowledged_completion(binding: &AgentTaskBinding) -> String {
    format!(
        "Completion retained across recovery; parent delivery is unacknowledged. Read agent_task/get for assignment {} attempt {}; do not replay the child.",
        binding.assignment_id, binding.attempt_id,
    )
}

fn missing_receipt_next_action(binding: &AgentTaskBinding) -> String {
    format!(
        "Inspect assignment {} attempt {} and the linked validation calls; check evidence freshness and supply the missing criterion report before accepting the result.",
        binding.assignment_id, binding.attempt_id,
    )
}

pub(crate) fn turn_interrupted_boundary(turn_id: &str) -> String {
    format!("Host terminal boundary for turn {turn_id}: turn interrupted; partial effects may remain.")
}

fn turn_aborted_boundary(turn_id: &str) -> String {
    format!("Host terminal boundary for turn {turn_id}: turn aborted; partial effects may remain.")
}

pub(crate) enum TerminalRecovery {
    SettledOrPending,
    Sealed(AssignmentId),
    Unattributed,
}

impl AgentTaskCoordinator {
    pub(crate) async fn abandon_agent_task_checked(
        &self,
        actor: TaskActor,
        assignment_id: AssignmentId,
        expected_attempt_id: Option<AttemptId>,
        reason: String,
    ) -> StoreResult<AgentReceipt> {
        let result = self.required_store()?
            .abandon_agent_task_checked(actor, assignment_id, expected_attempt_id, reason)
            .await;
        match &result {
            Ok(receipt) => self.forget_attempt_writes(receipt.attempt_id),
            Err(StoreError::AttemptSealed(attempt_id)) => self.forget_attempt_writes(*attempt_id),
            Err(_) => {}
        }
        result
    }

    // Terminal metrics may precede a durable seal. Never retire a ledger
    // solely on a live status or while a failed seal can still be retried.
    fn mark_receipt_sealed(&self, receipt: &AgentReceipt) {
        self.forget_attempt_writes(receipt.attempt_id);
        self.mark_attempt_terminal(receipt.assignment_id, receipt.attempt_id);
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Serialize durable assignment recovery and binding cache invalidation"
    )]
    pub(crate) async fn recover_unstarted_assignments(&self) -> StoreResult<()> {
        self.reconcile_pending_terminal_outcomes().await?;
        let Some(initialized) = self.store.get() else {
            return Ok(());
        };
        let threshold = Utc::now()
            - chrono::Duration::seconds(codex_agent_task_store::DEFAULT_WORKSPACE_LEASE_SECONDS);
        for (assignment, owner) in initialized
            .store
            .unstarted_assignments(&initialized.root_session_id)
            .await?
        {
            if let Some(owner) = owner.as_deref()
                && TaskLaunchLease::is_live(initialized.state_runtime.codex_home(), owner).await?
            {
                continue;
            }
            let update = self.assignment_update(assignment);
            let guard = Arc::clone(update.slot()).lock_owned().await;
            let store = Arc::clone(&initialized.store);
            let coordinator = self.clone();
            // A wait deadline may drop the observer during SQLite COMMIT.
            // Retain the assignment lock through cache publication.
            tokio::spawn(async move {
                let _update = update;
                let _guard = guard;
                let recovered = store.recover_unstarted_assignment(assignment, threshold, owner).await?;
                if let NonproductiveRecovery::Recovered { receipt, .. } = recovered {
                    coordinator.mark_receipt_sealed(&receipt);
                    coordinator.forget_binding(assignment);
                }
                Ok::<_, StoreError>(())
            }).await.map_err(std::io::Error::other)??;
        }
        self.release_stale_launch_bindings(initialized, None).await
    }

    pub(super) async fn release_stale_launch_bindings(
        &self,
        initialized: &InitializedTaskStore,
        agent_path: Option<&str>,
    ) -> StoreResult<()> {
        let home = initialized.state_runtime.codex_home();
        let coordinator = self.clone();
        initialized
            .store
            .release_stale_launch_bindings(&initialized.root_session_id, agent_path, |owner| async move {
                TaskLaunchLease::is_live(home, &owner).await
            }, move |assignment| coordinator.forget_binding(assignment))
            .await
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "One recovery pass owns terminal retry and reconciliation, independently of live tasks"
    )]
    pub(crate) async fn reconcile_pending_terminal_outcomes(&self) -> StoreResult<()> {
        let Some(initialized) = self.store.get() else {
            return Ok(());
        };
        let _recovery = self.terminal_recovery.lock().await;
        self.retry_terminal_dispatches().await;
        let through_sequence = initialized.store.terminal_outcome_high_water().await?.unwrap_or(0);
        let mut seen = HashSet::new();
        // Retention inserts SQLite-generated positive sequences. Restart from
        // the beginning each pass so rows that remain pending can be retried.
        let mut after_sequence = 0;
        while after_sequence < through_sequence {
            let page = initialized
                .store
                .pending_terminal_outcome_page(
                    &initialized.root_session_id,
                    after_sequence,
                    through_sequence,
                )
                .await?;
            let Some((last_sequence, _)) = page.last() else {
                break;
            };
            // Advance independently of decode, reconciliation or delivery.
            after_sequence = *last_sequence;
            for (sequence, pending) in page {
                if self.reconcile_terminal_outcome(sequence, pending).await {
                    seen.insert(sequence);
                }
            }
        }
        // Prune acknowledged and superseded rows after a complete pass.
        self.reconciled_terminal_outcomes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|_, sequence| seen.contains(sequence));
        Ok(())
    }

    async fn reconcile_terminal_outcome(
        &self,
        sequence: i64,
        pending: StoreResult<PendingTerminalOutcome>,
    ) -> bool {
        let pending = match pending {
            Ok(pending) => pending,
            Err(error) => {
                tracing::warn!(target: "codex_core::agent::task_coordinator", %error, "invalid terminal record retained; continuing unrelated recovery");
                return false;
            }
        };
        let key = (pending.binding.attempt_id, pending.turn_id.clone());
        if self
            .reconciled_terminal_outcomes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .is_some_and(|settled| *settled == sequence)
        {
            return true;
        }
        let binding = pending.binding;
        let result: StoreResult<()> = async {
            let status: AgentStatus = serde_json::from_str(&pending.status_json)?;
            let event: codex_protocol::protocol::EventMsg = serde_json::from_str(&pending.event_json)?;
            let path = AgentPath::try_from(binding.agent_path.as_str())
                .map_err(StoreError::InvalidAssignment)?;
            let thread = binding
                .thread_id
                .as_deref()
                .and_then(|id| ThreadId::from_string(id).ok())
                .ok_or_else(|| {
                    StoreError::CorruptData("pending terminal has no thread".into())
                })?;
            self.record_host_completion_and_seal(
                &binding, &path, thread, &pending.turn_id, &status, &event,
            ).await?;
            self.record_host_completion_observation(&binding, thread,
                &crate::agent::status::parent_delivery_origin(&pending.turn_id),
                unacknowledged_completion(&binding), None).await?;
            // Receipt recovery is not parent delivery. Retain the original
            // event until the delivery owner acknowledges it explicitly.
            Ok(())
        }
        .await;
        let settled = match result {
            Ok(()) => true,
            // A superseded attempt can never accept this evidence.
            Err(error @ StoreError::AttemptNotActive(_)) => {
                tracing::warn!(target: "codex_core::agent::task_coordinator", attempt_id = %binding.attempt_id, %error,
                    "terminal outcome belongs to a superseded attempt; retained without further reconciliation");
                true
            }
            Err(error) => {
                tracing::warn!(target: "codex_core::agent::task_coordinator", attempt_id = %binding.attempt_id, %error,
                    "terminal reconciliation remains pending; continuing unrelated recovery");
                false
            }
        };
        if settled {
            self.reconciled_terminal_outcomes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(key, sequence);
        }
        settled
    }

    async fn retry_terminal_dispatches(&self) {
        let pending: Vec<_> = self.bindings.read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retry_terminal_dispatches.iter()
            .map(|(key, retry)| (key.clone(), retry.clone()))
            .collect();
        for ((attempt_id, turn_id), retry) in pending {
            let result = if super::super::status::is_final(&retry.status) {
                self.retain_terminal_outcome(retry.binding, turn_id.clone(), &retry.status, &retry.event)
                    .await.map(|_| ())
            } else if let Some(thread_id) = retry.binding.thread_id.as_deref()
                .and_then(|id| ThreadId::from_string(id).ok())
            {
                self.record_host_completion_observation(
                    &retry.binding, thread_id, &turn_id,
                    turn_interrupted_boundary(&turn_id), None,
                ).await
            } else {
                Err(StoreError::CorruptData("terminal dispatch retry has no thread".into()))
            };
            match result {
                Ok(()) | Err(StoreError::AttemptNotActive(_)) => {
                    self.bindings.write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .retry_terminal_dispatches.remove(&(attempt_id, turn_id));
                }
                Err(error) => {
                    // An ambiguous commit or conflicting retry can already
                    // have an authoritative row for this exact turn.
                    let retained = match self.store.get() {
                        Some(initialized) => initialized.store
                            .has_retained_terminal_dispatch(attempt_id, Some(&turn_id))
                            .await.unwrap_or(false),
                        None => false,
                    };
                    if retained {
                        self.bindings.write()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .retry_terminal_dispatches.remove(&(attempt_id, turn_id.clone()));
                    }
                    warn!(target: "codex_core::agent::task_coordinator", %attempt_id, %turn_id, %error, retained,
                        "exact terminal dispatch could not be retried");
                }
            }
        }
    }

    pub(crate) async fn retain_terminal_outcome(
        &self,
        binding: AgentTaskBinding,
        turn_id: String,
        status: &AgentStatus,
        event: &codex_protocol::protocol::EventMsg,
    ) -> StoreResult<bool> {
        self.require_root_scope(&binding.root_session_id)?;
        let attempt_id = binding.attempt_id;
        let retained = self.required_store()?
            .retain_terminal_outcome(
                binding,
                turn_id.clone(),
                serde_json::to_string(status)?,
                serde_json::to_string(event)?,
            )
            .await?;
        // A successful write transfers custody to the durable pending row; a
        // stale attempt has no fallback authority. On error keep the live fence.
        self.finish_terminal_dispatch(attempt_id, &turn_id);
        Ok(retained)
    }

    pub(crate) async fn acknowledge_terminal_outcome(&self, attempt: AttemptId, turn_id: &str) -> StoreResult<()> {
        self.required_store()?
            .acknowledge_terminal_outcome(attempt, turn_id)
            .await?;
        // If a recovery pass has already read the row, keep its processed
        // marker until it completes. Delivery never waits for a recovery pass.
        if let Ok(_recovery) = self.terminal_recovery.try_lock() {
            self.reconciled_terminal_outcomes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&(attempt, turn_id.to_owned()));
        }
        Ok(())
    }

    pub(crate) async fn record_host_completion_and_seal(
        &self,
        binding: &AgentTaskBinding,
        agent_path: &AgentPath,
        thread_id: ThreadId,
        turn_id: &str,
        status: &AgentStatus,
        event: &EventMsg,
    ) -> StoreResult<()> {
        if binding.thread_id.as_deref() != Some(thread_id.to_string().as_str()) {
            return Ok(());
        }
        let summary = terminal_completion_diagnostics(turn_id, event)
            .ok_or_else(|| StoreError::CorruptData("pending terminal event is not terminal".into()))?;
        self.mark_attempt_terminal(binding.assignment_id, binding.attempt_id);
        let store = self.required_store()?;
        if matches!(status, AgentStatus::Completed(_) | AgentStatus::CompletedWithSurface { .. }) {
            let mut publication = store.record_host_completion_deferred(
                binding.attempt_id, format!("{thread_id}:{turn_id}"), summary,
            ).await?;
            let result = self.seal_missing_receipt_with_host_completion(
                agent_path, thread_id, status, binding.attempt_id, Some(turn_id), Some(&mut publication),
            ).await;
            // An existing receipt or unresolved seal still needs its actual
            // host evidence. This is idempotent after an atomic publication.
            let published = publication.publish().await;
            match result {
                Ok(_) => published,
                Err(error) => {
                    if let Err(publication_error) = published {
                        warn!(target: "codex_core::agent::task_coordinator", %publication_error, "host completion fallback remains owned");
                    }
                    Err(error)
                }
            }
        } else {
            // Failures, stops and cancellation are actionable immediately.
            self.record_host_completion_observation(binding, thread_id, turn_id, summary, Some(status)).await?;
            self.seal_missing_receipt_with_host_completion(
                agent_path, thread_id, status, binding.attempt_id, Some(turn_id), None,
            ).await?;
            Ok(())
        }
    }

    pub(crate) async fn record_host_completion_observation(
        &self,
        binding: &AgentTaskBinding,
        thread_id: ThreadId,
        turn_id: &str,
        summary: String,
        status: Option<&AgentStatus>,
    ) -> StoreResult<()> {
        if binding.thread_id.as_deref() != Some(thread_id.to_string().as_str()) {
            return Ok(());
        }
        let cause = match status {
            Some(AgentStatus::Stopped { stop_cause, .. }) => serde_json::to_value(stop_cause)?
                .as_str()
                .map(str::to_owned),
            _ => None,
        };
        self.required_store()?
            .record_host_completion_with_stop_cause(
                binding.attempt_id,
                format!("{thread_id}:{turn_id}"),
                summary,
                cause,
            )
            .await
    }

    pub(crate) fn own_terminal_dispatch(
        &self,
        binding: AgentTaskBinding,
        turn_id: String,
    ) -> TerminalDispatchOwner {
        self.begin_terminal_dispatch(&binding, &turn_id);
        TerminalDispatchOwner { coordinator: self.clone(), binding, turn_id }
    }

    pub(crate) fn park_terminal_dispatch(
        &self,
        binding: &AgentTaskBinding,
        turn_id: &str,
        status: AgentStatus,
        event: EventMsg,
    ) {
        let mut bindings = self.bindings.write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if bindings.pending_terminal_dispatches.get(&binding.attempt_id)
            .is_some_and(|turns| turns.contains(turn_id))
        {
            bindings.retry_terminal_dispatches.insert(
                (binding.attempt_id, turn_id.to_owned()),
                TerminalDispatchRetry { binding: binding.clone(), status, event },
            );
        }
    }

    pub(crate) fn begin_terminal_dispatch(&self, binding: &AgentTaskBinding, turn_id: &str) {
        let mut bindings = self.bindings.write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if bindings.by_assignment.get(&binding.assignment_id)
            .is_some_and(|current| current.attempt_id == binding.attempt_id
                && current.thread_id == binding.thread_id)
        {
            bindings.pending_terminal_dispatches
                .entry(binding.attempt_id)
                .or_default()
                .insert(turn_id.to_owned());
        }
    }

    pub(crate) fn finish_terminal_dispatch(&self, attempt_id: AttemptId, turn_id: &str) {
        let mut bindings = self.bindings.write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(turns) = bindings.pending_terminal_dispatches.get_mut(&attempt_id)
            && turns.remove(turn_id)
            && turns.is_empty()
        {
            bindings.pending_terminal_dispatches.remove(&attempt_id);
        }
    }

    fn live_terminal_dispatch_pending(&self, attempt_id: AttemptId) -> bool {
        let bindings = self.bindings.read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        bindings.pending_terminal_dispatches.contains_key(&attempt_id)
            || bindings.retry_terminal_dispatches.keys().any(|(attempt, _)| *attempt == attempt_id)
    }

    /// A status-only fallback cannot preempt either the live terminal producer
    /// or the existing paged reconciliation owner of a retained event.
    pub(crate) async fn seal_missing_receipt_for_attempt(
        &self,
        agent_path: &AgentPath,
        expected_thread_id: ThreadId,
        status: &AgentStatus,
        expected_attempt_id: AttemptId,
    ) -> StoreResult<TerminalRecovery> {
        self.seal_missing_receipt_with_host_completion(
            agent_path, expected_thread_id, status, expected_attempt_id, None, None,
        ).await
    }

    async fn terminal_dispatch_pending(
        &self,
        store: &LocalAgentTaskStore,
        attempt_id: AttemptId,
    ) -> StoreResult<bool> {
        Ok(self.live_terminal_dispatch_pending(attempt_id)
            || store.has_retained_terminal_outcome(attempt_id).await?
            || self.live_terminal_dispatch_pending(attempt_id))
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Fence stalled recovery against local attempt and binding transitions"
    )]
    pub(crate) async fn recover_stalled_binding(
        &self,
        observed: &AgentTaskBinding,
        no_progress_before: DateTime<Utc>,
    ) -> StoreResult<Option<NonproductiveRecovery>> {
        let update = self.assignment_update(observed.assignment_id);
        let _guard = update.lock().await;
        self.require_root_scope(&observed.root_session_id)?;
        let store = self.required_store()?;
        if !store.get_agent_task_binding(observed.assignment_id).await?.is_some_and(|current| {
            current.attempt_id == observed.attempt_id && current.thread_id == observed.thread_id
        }) {
            return Ok(None);
        }
        if self.terminal_dispatch_pending(store.as_ref(), observed.attempt_id).await? {
            return Ok(None);
        }
        let recovery = store
            .recover_nonproductive_assignment_for_attempt(
                observed.assignment_id, observed.attempt_id, no_progress_before,
            )
            .await?;
        if let NonproductiveRecovery::Recovered { receipt, .. } = &recovery {
            self.forget_attempt_writes(receipt.attempt_id);
            self.mark_attempt_abandoned(receipt.assignment_id, receipt.attempt_id);
        } else if matches!(recovery, NonproductiveRecovery::NotEligible)
            && (store.has_retained_terminal_outcome(observed.attempt_id).await?
                || self.live_terminal_dispatch_pending(observed.attempt_id))
        {
            // SQLite may have seen custody acquired after the initial check.
            // Do not reinterpret that refusal as permission to send a nudge.
            return Ok(None);
        }
        Ok(Some(recovery))
    }

    pub(crate) async fn stalled_nudge_binding_is_current(
        &self,
        observed: &AgentTaskBinding,
        reserved_at: DateTime<Utc>,
    ) -> StoreResult<bool> {
        self.require_root_scope(&observed.root_session_id)?;
        Ok(!self.live_terminal_dispatch_pending(observed.attempt_id)
            && self.required_store()?.stalled_nudge_reservation_is_current(observed, reserved_at).await?
            && !self.live_terminal_dispatch_pending(observed.attempt_id))
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Keep lease-fenced recovery ordered with local attempt and binding transitions"
    )]
    async fn seal_missing_receipt_with_host_completion(
        &self,
        agent_path: &AgentPath,
        expected_thread_id: ThreadId,
        status: &AgentStatus,
        expected_attempt_id: AttemptId,
        retained_turn_id: Option<&str>,
        mut host_completion: Option<&mut codex_agent_task_store::DeferredHostCompletionWake>,
    ) -> StoreResult<TerminalRecovery> {
        let expected_thread_id = expected_thread_id.to_string();
        let current = || self.binding_for_agent_path(agent_path).filter(|binding| {
            binding.thread_id.as_deref() == Some(expected_thread_id.as_str())
                && binding.attempt_id == expected_attempt_id
        });
        let Some(binding) = current() else {
            return Ok(TerminalRecovery::SettledOrPending);
        };
        let update = self.assignment_update(binding.assignment_id);
        let _guard = update.lock().await;
        // Neither a replacement path nor a successor attempt inherits this event.
        if !current().is_some_and(|latest| latest.assignment_id == binding.assignment_id) {
            return Ok(TerminalRecovery::SettledOrPending);
        }
        let store = self.required_store()?;
        let mut task = store.get_agent_task(binding.assignment_id, Some(0)).await?;
        if self.retire_settled_attempt_writes(&binding, &task) {
            if task.current_attempt.attempt_id == binding.attempt_id
                && let Some(publication) = host_completion.as_mut()
            {
                publication.publish().await?;
            }
            return Ok(TerminalRecovery::SettledOrPending);
        }
        if retained_turn_id.is_none()
            && self.terminal_dispatch_pending(store.as_ref(), binding.attempt_id).await?
        {
            return Ok(TerminalRecovery::SettledOrPending);
        }
        // An amendment reuses the thread, not its last status. A correction
        // needs a turn-bound outcome; otherwise only its idle lease applies.
        if retained_turn_id.is_none() && task.current_attempt.ordinal != 0 {
            return Ok(TerminalRecovery::Unattributed);
        }
        if super::super::status::is_final(status)
            && task
                .validation_calls
                .iter()
                .any(|call| !call.status.is_terminal())
        {
            // A running validation lease makes settlement non-immediate. Keep
            // the host boundary actionable without implying a receipt exists.
            if let Some(publication) = host_completion.as_mut() {
                publication.publish().await?;
            }
            if let Some(turn_id) = retained_turn_id {
                // The exact retained outcome must win. Settle only expired
                // validation leases; do not generate a nonproductive receipt.
                if !store.settle_retained_terminal_validation_calls(
                    binding.assignment_id, binding.attempt_id, turn_id,
                ).await? {
                    return Err(StoreError::InvalidAssignment(
                        "retained terminal outcome is waiting for active validation leases".into(),
                    ));
                }
                task = store.get_agent_task(binding.assignment_id, Some(0)).await?;
                if self.retire_settled_attempt_writes(&binding, &task) {
                    return Ok(TerminalRecovery::SettledOrPending);
                }
            } else {
                match store.recover_nonproductive_assignment_for_attempt(
                    binding.assignment_id, binding.attempt_id, Utc::now(),
                ).await? {
                    NonproductiveRecovery::Recovered { receipt, .. } => {
                        self.mark_receipt_sealed(&receipt);
                        return Ok(TerminalRecovery::Sealed(receipt.assignment_id));
                    }
                    NonproductiveRecovery::Suspended(_) => return Ok(TerminalRecovery::SettledOrPending),
                    NonproductiveRecovery::NotEligible => {
                        // A durable row may have won since the original check.
                        if self.terminal_dispatch_pending(store.as_ref(), binding.attempt_id).await? {
                            return Ok(TerminalRecovery::SettledOrPending);
                        }
                    }
                }
            }
        }
        let validation_call_ids = task
            .validation_calls
            .iter()
            .filter(|call| call.attempt_id == binding.attempt_id && call.status.is_terminal())
            .map(|call| call.call_id.clone())
            .collect();
        let (outcome, summary) = match status {
            AgentStatus::Stopped {
                last_agent_message,
                stop_cause,
            } => (
                AgentStatusClaim::NeedsMain,
                format!(
                    "Execution stopped: {stop_cause:?}. {}",
                    last_agent_message
                        .as_deref()
                        .unwrap_or(crate::agent_communication::completion::NO_AUTHORED_REPORT)
                ),
            ),
            AgentStatus::Completed(Some(message)) if !message.trim().is_empty() => {
                (AgentStatusClaim::Completed, message.clone())
            }
            AgentStatus::CompletedWithSurface {
                last_agent_message, ..
            } => (
                AgentStatusClaim::Completed,
                last_agent_message
                    .clone()
                    .filter(|message| !message.trim().is_empty())
                    .unwrap_or_else(|| SURFACED_RESULT_SUMMARY.to_string()),
            ),
            AgentStatus::Errored(message) => (AgentStatusClaim::Failed, message.clone()),
            AgentStatus::Shutdown => (
                AgentStatusClaim::Abandoned,
                SHUTDOWN_SUMMARY.to_string(),
            ),
            _ => (
                AgentStatusClaim::NeedsMain,
                STOPPED_SUMMARY.to_string(),
            ),
        };
        let receipt = ReceiptDraft {
            status: AgentStatusClaim::NeedsMain,
            summary: format!(
                "typed agent {agent_path}, attempt {}, stopped with execution outcome {outcome:?} without submitting a receipt: {summary}", binding.attempt_id
            ),
            criterion_results: task
                .assignment
                .effective_criteria(task.current_attempt.amendment.as_ref())
                .iter()
                .map(|criterion| CriterionResult {
                    evidence_ref: None,
                    criterion_id: criterion.id.clone(),
                    status: CriterionStatus::NotRun,
                    evidence: Some(CRITERION_NOT_REPORTED.to_string()),
                })
                .collect(),
            declared_changes: Vec::new(),
            validation_call_ids,
            blockers: vec![NO_VALID_RECEIPT.to_string()],
            risks: Vec::new(),
            next_action: Some(missing_receipt_next_action(&binding)),
            host_written_paths: None,
        };
        let result = if let Some(publication) = host_completion {
            publication.seal_receipt(receipt).await
        } else {
            store
                .submit_agent_receipt(binding.attempt_id, receipt)
                .await
        };
        match result {
            Ok(receipt) => {
                self.mark_receipt_sealed(&receipt);
                Ok(TerminalRecovery::Sealed(receipt.assignment_id))
            }
            Err(error) => {
                let task = store.get_agent_task(binding.assignment_id, Some(0)).await?;
                if self.retire_settled_attempt_writes(&binding, &task) {
                    self.mark_task_inactive(binding.assignment_id, binding.attempt_id);
                    Ok(TerminalRecovery::SettledOrPending)
                } else {
                    Err(error)
                }
            }
        }
    }

    fn retire_settled_attempt_writes(&self, binding: &AgentTaskBinding, task: &AgentTask) -> bool {
        let settled = task.current_attempt.attempt_id != binding.attempt_id
            || task.receipt.is_some()
            || task.current_attempt.state.is_terminal();
        if settled {
            self.forget_attempt_writes(binding.attempt_id);
        }
        settled
    }
}

#[derive(Clone)]
pub(super) struct TerminalDispatchRetry {
    binding: AgentTaskBinding,
    status: AgentStatus,
    event: EventMsg,
}

pub(crate) struct TerminalDispatchOwner {
    coordinator: AgentTaskCoordinator,
    binding: AgentTaskBinding,
    turn_id: String,
}

impl Drop for TerminalDispatchOwner {
    fn drop(&mut self) {
        self.coordinator.finish_terminal_dispatch(self.binding.attempt_id, &self.turn_id);
    }
}

fn terminal_assessment(event: &EventMsg) -> Option<&TurnCompletionAssessment> {
    match event {
        EventMsg::TurnComplete(event) => event.timing.as_ref(),
        EventMsg::TurnAborted(event) => event.timing.as_ref(),
        _ => None,
    }
    .and_then(|timing| timing.completion_assessment.as_ref())
}

pub(crate) fn terminal_completion_diagnostics(turn_id: &str, event: &EventMsg) -> Option<String> {
    match event {
        EventMsg::TurnComplete(completed) => Some(
            terminal_assessment(event)
                .and_then(|assessment| assessment.bounded_summary(&completed.turn_id))
                .unwrap_or_else(|| crate::agent::status::NO_COMPLETION_DIAGNOSTICS.to_string()),
        ),
        EventMsg::TurnAborted(_) => Some(turn_aborted_boundary(turn_id)),
        _ => None,
    }
}
