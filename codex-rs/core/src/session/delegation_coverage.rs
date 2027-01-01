//! Durable delegation coverage from dispatch through receipt settlement.

mod plan_status;

use super::*;
use codex_verification::delegation::Settlement;
use std::sync::Arc;
use tracing::debug;
use tracing::warn;
use super::conversation_history::HISTORY_GATE_CLOSED;

const FOLLOWUP_NEVER_QUEUED: &str =
    "The follow-up never entered the mailbox; no instruction was delegated.";
const DISPATCH_FAILED_BEFORE_LAUNCH: &str =
    "The dispatch returned an error before any worker launched; nothing was delegated.";

/// Reconciliation transfers custody, never semantic acceptance.
fn delegation_settlement(task: &codex_agent_task_store::AgentTask) -> Option<String> {
    let Settlement::ReceiptOnly(scope) = task.delegation_coverage?.settlement else {
        return None;
    };
    let receipt = task.receipt.as_ref()?;
    let summary = receipt.summary.trim();
    let end = summary.char_indices().nth(600).map_or(summary.len(), |(offset, _)| offset);
    Some(format!(
        "Worker assignment {} attempt {} sealed a completed receipt. {scope} Worker summary: {}",
        receipt.assignment_id,
        receipt.attempt_id,
        &summary[..end],
    ))
}

// The mailbox can return a prior acknowledgement. Serialize retries through
// refusal settlement, including when a cancelled observer drops its waiter.
#[derive(Default)]
struct FollowupAdmission(Arc<tokio::sync::Mutex<()>>);

struct UnlaunchedDispatch {
    session: Arc<Session>,
    turn_id: String,
    call_id: String,
    followup: Option<tokio::sync::OwnedMutexGuard<()>>,
}

enum DispatchBoundary {
    // Auto-refuse on drop until an owner takes responsibility for rollback.
    Preparing { _commit: DurableHistoryCommitInFlight },
    // A queued worker. Its row stays open and is refused on drop, but nothing may
    // wait for a commit that can be minutes away.
    Queued,
    // Only confirmed rollback may settle this row. Keep the parent's commit
    // barrier live until refusal registers its own writer or certainty is lost.
    LaunchOwned { _commit: DurableHistoryCommitInFlight },
    Mailbox,
}

pub(crate) struct PendingDelegation {
    pub(crate) id: String,
    owner: Option<UnlaunchedDispatch>,
    boundary: DispatchBoundary,
}

impl PendingDelegation {
    pub(crate) fn is_fresh(&self) -> bool {
        self.owner.is_some()
    }

    /// Persist the host-assigned identity before any child can receive input.
    /// If the waiter drops, the preparing owner still orders refusal with this writer.
    pub(crate) async fn bind_spawn(
        &self,
        assignment_id: codex_agent_task_store::AssignmentId,
    ) -> std::io::Result<()> {
        let owner = self.owner.as_ref().filter(|owner| {
            owner.followup.is_none() && matches!(self.boundary, DispatchBoundary::Preparing { .. })
        }).ok_or_else(|| std::io::Error::other("spawn coverage is no longer preparing"))?;
        let session = Arc::clone(&owner.session);
        let binding = codex_conversation::plan_store::PlanSpawnBinding {
            sender_thread_id: session.thread_id.to_string(),
            turn_id: owner.turn_id.clone(),
            call_id: owner.call_id.clone(),
            assignment_id,
        };
        let in_flight = session.retain_tool_dispatch_commit();
        owner.session.terminal_tasks.spawn(async move {
            let _commit = in_flight;
            let store = &session.services.plan_store;
            let _publication = store.publication_guard().await;
            let _history = session.history_commit_guard().await?;
            let staged = store.stage_spawn_binding(binding).await?;
            session.publish_delegation_coverage(Some(staged), None).await
        }).await.map_err(std::io::Error::other)?
    }

    /// Keeps the row open for a worker that starts later in this turn.
    pub(crate) fn queue(&mut self) {
        if matches!(self.boundary, DispatchBoundary::Preparing { .. }) {
            self.boundary = DispatchBoundary::Queued;
        }
    }

    /// Takes up the commit barrier again, now that the queued worker is about to start.
    pub(crate) fn resume(&mut self) {
        if matches!(self.boundary, DispatchBoundary::Queued)
            && let Some(owner) = &self.owner
        {
            self.boundary = DispatchBoundary::Preparing { _commit: owner.session.retain_tool_dispatch_commit() };
        }
    }

    pub(crate) fn transfer_to_launch(&mut self) {
        self.boundary = match std::mem::replace(&mut self.boundary, DispatchBoundary::Mailbox) {
            DispatchBoundary::Preparing { _commit } => DispatchBoundary::LaunchOwned { _commit },
            other => other,
        };
    }

    /// After this boundary even a lost mailbox response is not proof of refusal.
    pub(crate) fn begin_dispatch(&mut self) {
        self.boundary = DispatchBoundary::Mailbox;
    }

    pub(crate) async fn refused(mut self) -> std::io::Result<()> {
        if let Some(owner) = self.owner.take() {
            owner.settle().await.map_err(std::io::Error::other)??;
        }
        Ok(())
    }
}

impl Drop for PendingDelegation {
    fn drop(&mut self) {
        // A cancellation supervisor may drop the waiter while the retained
        // plan publication or launch preparation is still running.
        if matches!(self.boundary, DispatchBoundary::Preparing { .. } | DispatchBoundary::Queued)
            && let Some(owner) = self.owner.take()
        {
            drop(owner.settle());
        }
    }
}

impl Session {
    // Callers hold publication and history guards through this durable handoff.
    // A failed append or sync drops the stage without advancing live coverage.
    async fn publish_delegation_coverage(
        &self,
        staged: Option<codex_conversation::plan_store::StagedPlanUpdate<'_>>,
        delivery: Option<(&TurnContext, candidate::Delivery)>,
    ) -> std::io::Result<()> {
        if let Some(staged) = staged {
            self.persist_rollout_items_then_sync(&[
                RolloutItem::ResponseItem(staged.snapshot_item()),
            ]).await?;
            if let Some((turn, binding)) = delivery {
                candidate::commit_published(staged, turn, &[binding]);
            } else {
                staged.commit_published();
            }
        }
        Ok(())
    }

    pub(crate) async fn retain_delegation_coverage(
        self: &Arc<Self>,
        turn: &TurnContext,
        call_id: &str,
    ) -> std::io::Result<PendingDelegation> {
        self.retain_delegation_coverage_inner(turn, call_id, None).await
    }

    pub(crate) async fn retain_typed_followup_coverage(
        self: &Arc<Self>,
        turn: &TurnContext,
        call_id: &str,
        receiver: ThreadId,
        attempt: crate::agent::task_coordinator::TypedFollowupAttempt,
        message_id: String,
    ) -> std::io::Result<PendingDelegation> {
        self.retain_delegation_coverage_inner(turn, call_id, Some((receiver, attempt, message_id))).await
    }

    // Order durable delegation coverage with plan publication and steering.
    async fn retain_delegation_coverage_inner(
        self: &Arc<Self>,
        turn: &TurnContext,
        call_id: &str,
        followup: Option<(ThreadId, crate::agent::task_coordinator::TypedFollowupAttempt, String)>,
    ) -> std::io::Result<PendingDelegation> {
        let admission = if followup.is_some() {
            let gate = turn.extension_data.get_or_init(FollowupAdmission::default);
            Some(Arc::clone(&gate.0).lock_owned().await)
        } else {
            None
        };
        let session = Arc::clone(self);
        let turn_id = turn.sub_id.clone();
        let call_id = call_id.to_string();
        let in_flight = self.retain_tool_dispatch_commit();
        let coverage = self.terminal_tasks.spawn(async move {
            let store = &session.services.plan_store;
            let _publication = store.publication_guard().await;
            let _history = session.history_commit_guard().await?;
            // The row tracks the worker. The user's input is no new obligation because of it.
            let (id, fresh, staged) = store.stage_delegation_dispatch(
                &turn_id, &call_id, followup.is_some(),
            ).await?;
            if let Some((receiver, attempt, message_id)) = followup {
                // A missing owner or refused binding drops the unpublished
                // stage. The mailbox still requires BOTH durable publications.
                let coordinator = session.services.agent_control.task_coordinator();
                let (Some(tasks), Some(root)) = (coordinator.store(), coordinator.root_session_id()) else {
                    return Err(std::io::Error::other("follow-up coverage owner is unavailable"));
                };
                tasks.register_followup_dispatch(codex_agent_task_store::FollowupCoverage {
                    root_session_id: &root,
                    sender_thread_id: &session.thread_id.to_string(),
                    turn_id: &turn_id,
                    call_id: &call_id,
                    coverage_id: &id,
                    receiver_thread_id: &receiver.to_string(),
                    assignment_id: attempt.assignment_id,
                    attempt_id: attempt.attempt_id,
                    message_id: &message_id,
                }, fresh).await.map_err(std::io::Error::other)?;
            }
            session.publish_delegation_coverage(staged, None).await?;
            Ok::<_, std::io::Error>(PendingDelegation {
                id,
                owner: fresh.then(|| UnlaunchedDispatch {
                    session: Arc::clone(&session), turn_id, call_id, followup: admission,
                }),
                boundary: DispatchBoundary::Preparing { _commit: in_flight },
            })
        }).await.map_err(std::io::Error::other)??;
        let _ = turn.extension_data.get_or_init(
            crate::output_item_completion::DeferredFinalOutput::default,
        );
        Ok(coverage)
    }

    /// Prime the live attempt cache. The durable plan binding remains authoritative.
    pub(crate) fn record_delegation_dispatch(
        &self,
        turn: &TurnContext,
        call_id: &str,
        coverage_id: &str,
        assignment_id: codex_agent_task_store::AssignmentId,
    ) {
        let dispatches = self
            .services
            .session_extension_data
            .get_or_init(DelegationDispatches::default);
        let mut open = dispatches.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        // New work on an assignment makes an earlier examined attempt stale.
        for dispatch in open.iter_mut().filter(|dispatch| dispatch.assignment_id == assignment_id) {
            dispatch.examined_attempt = None;
        }
        if open.iter().all(|dispatch| dispatch.coverage_id != coverage_id) {
            open.push(DelegationDispatch {
                coverage_id: coverage_id.to_string(),
                turn_id: turn.sub_id.clone(),
                call_id: call_id.to_string(),
                assignment_id,
                examined_attempt: None,
            });
        }
    }

    /// Close only the sender's delivery row. Failed or incomplete work stays
    /// with the parent; user requirements and runtime evidence are separate.
    pub(crate) async fn settle_completed_delegations(self: &Arc<Self>) {
        self.settle_delivered_followups().await;
        self.settle_spawn_rows(None, None, None).await;
    }

    pub(crate) async fn settle_spawn_rows(
        self: &Arc<Self>,
        selected: Option<&std::collections::HashMap<
            codex_agent_task_store::AssignmentId,
            codex_agent_task_store::AttemptId,
        >>,
        cancellation: Option<&tokio_util::sync::CancellationToken>,
        deadline: Option<tokio::time::Instant>,
    ) {
        let mut bindings = self.services.plan_store.open_spawn_bindings(&self.thread_id.to_string()).await;
        if bindings.is_empty() {
            return;
        }
        let coordinator = self.services.agent_control.task_coordinator();
        // Runtime metrics and cached bindings can miss a receipt or correction committed
        // by another owner. Use them neither to prove liveness nor to skip a newer attempt.
        let observed;
        let eligible = match selected {
            Some(attempts) => attempts,
            None => {
                let (Some(store), Some(root)) = (coordinator.store(), coordinator.root_session_id()) else {
                    return;
                };
                let assignments = bindings.values().map(|binding| binding.assignment_id).collect::<Vec<_>>();
                let attempts = match store.observe_spawn_attempts(&root, &assignments).await {
                    Ok(attempts) => attempts,
                    Err(error) => {
                        debug!(target: "codex_core::session", %error, "spawn attempt observations unavailable; coverage stays open");
                        return;
                    }
                };
                observed = attempts.into_iter().filter_map(|(assignment, (attempt, state))| {
                    state.is_terminal().then_some((assignment, attempt))
                }).collect();
                &observed
            }
        };
        let dispatches = self.services.session_extension_data.get_or_init(DelegationDispatches::default);
        let candidates = {
            let mut cached = dispatches.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            cached.retain(|entry| {
                if bindings.get(&entry.coverage_id).is_some_and(|binding| {
                    binding.assignment_id == entry.assignment_id && binding.turn_id == entry.turn_id
                        && binding.call_id == entry.call_id
                }) {
                    bindings.remove(&entry.coverage_id);
                    true
                } else {
                    false
                }
            });
            cached.extend(bindings.into_iter().map(|(coverage_id, binding)| DelegationDispatch {
                coverage_id, turn_id: binding.turn_id, call_id: binding.call_id,
                assignment_id: binding.assignment_id, examined_attempt: None,
            }));
            cached.iter()
                .filter_map(|dispatch| {
                    let attempt = *eligible.get(&dispatch.assignment_id)?;
                    (dispatch.examined_attempt != Some(attempt)).then(|| (dispatch.clone(), attempt))
                })
                .collect::<Vec<_>>()
        };
        for (dispatch, expected_attempt) in candidates {
            let task = match coordinator.get_agent_task(dispatch.assignment_id, Some(0)).await {
                Ok(task) => task,
                Err(error) => {
                    debug!(target: "codex_core::session", %error, assignment_id = %dispatch.assignment_id, "delegation coverage left open: task unavailable");
                    continue;
                }
            };
            if !task.current_attempt.state.is_terminal() || task.current_attempt.attempt_id != expected_attempt {
                continue;
            }
            match task.delegation_coverage.map(|coverage| coverage.settlement) {
                Some(Settlement::ReceiptOnly(_)) => {}
                // Cache only immutable misses. A pending gate, live source or
                // prerequisite can still recover on this exact attempt.
                Some(Settlement::Ineligible) => {
                    let mut open = dispatches.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(entry) = open.iter_mut().find(|entry| entry.coverage_id == dispatch.coverage_id) {
                        entry.examined_attempt = Some(task.current_attempt.attempt_id);
                    }
                    continue;
                }
                Some(Settlement::AwaitingReceipt | Settlement::Recheck) | None => continue,
            }
            let session = Arc::clone(self);
            let staged_dispatch = dispatch.clone();
            let stop = cancellation.map(CancellationToken::child_token).unwrap_or_default();
            let _stop_on_drop = stop.clone().drop_guard();
            let commit = self.retain_tool_dispatch_commit();
            let writer = self.terminal_tasks.spawn(async move {
                let _commit = commit;
                let prepare = async {
                    let store = &session.services.plan_store;
                    let _publication = store.publication_guard().await;
                    let _history = session.history_commit_guard().await?;
                    // Re-observe the exact eligible attempt after publication and
                    // history waits. A superseding correction or stale source
                    // must not settle the original parent's durable row.
                    let settlement_turn = session.settlement_turn().await;
                    let coordinator = session.services.agent_control.task_coordinator();
                    let (Some(tasks), Some(root)) = (coordinator.store(), coordinator.root_session_id())
                        else { return Ok(None); };
                    let Some((observed, guard)) = tasks.guard_spawn_settlement(
                        &root, staged_dispatch.assignment_id, expected_attempt,
                    ).await.map_err(std::io::Error::other)? else { return Ok(None); };
                    let Some(evidence) = delegation_settlement(&observed) else {
                        return Ok(None);
                    };
                    let binding = codex_conversation::plan_store::PlanSpawnBinding {
                        sender_thread_id: session.thread_id.to_string(),
                        turn_id: staged_dispatch.turn_id.clone(),
                        call_id: staged_dispatch.call_id.clone(),
                        assignment_id: staged_dispatch.assignment_id,
                    };
                    let staged = store.stage_completed_spawn(&binding, &evidence).await?;
                    Ok::<_, std::io::Error>(Some((_publication, _history, staged, settlement_turn, guard)))
                };
                let prepared = tokio::select! {
                    biased;
                    _ = stop.cancelled() => return,
                    _ = async {
                        if let Some(end) = deadline {
                            tokio::time::sleep_until(end).await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    } => return,
                    result = prepare => result,
                };
                let result = async {
                    let Some((_publication, _history, staged, settlement_turn, _guard)) = prepared? else { return Ok(()); };
                    if stop.is_cancelled() || deadline.is_some_and(|end| tokio::time::Instant::now() >= end) {
                        return Ok(());
                    }
                    let delivery = candidate::Delivery::Exact(staged_dispatch.assignment_id, expected_attempt);
                    session.publish_delegation_coverage(staged, settlement_turn.as_deref().map(|turn| (turn, delivery))).await?;
                    let open = session.services.session_extension_data.get_or_init(DelegationDispatches::default);
                    open.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                        .retain(|entry| entry.coverage_id != staged_dispatch.coverage_id);
                    Ok::<_, std::io::Error>(())
                }.await;
                if let Err(error) = result {
                    warn!(target: "codex_core::session", %error, "completed delegation coverage could not be settled");
                }
            });
            if let Err(error) = writer.await {
                warn!(target: "codex_core::session", %error, "delegation settlement owner failed");
            }
        }
    }

    /// Close the delivery row of a worker whose work the host handed to another one or ended
    /// itself. The reason names who answers for the work now; it accepts nothing.
    pub(crate) async fn settle_replaced_delegation(
        self: &Arc<Self>,
        assignment_id: codex_agent_task_store::AssignmentId,
        reason: String,
    ) {
        let session = Arc::clone(self);
        let commit = self.retain_tool_dispatch_commit();
        let writer = self.terminal_tasks.spawn(async move {
            let _commit = commit;
            let store = &session.services.plan_store;
            let _publication = store.publication_guard().await;
            let _history = session.history_commit_guard().await?;
            let bindings = store.open_spawn_bindings(&session.thread_id.to_string()).await;
            for binding in bindings.into_values().filter(|binding| binding.assignment_id == assignment_id) {
                let staged = store.stage_completed_spawn(&binding, &reason).await?;
                session.publish_delegation_coverage(staged, None).await?;
            }
            Ok::<_, std::io::Error>(())
        });
        if let Err(error) = writer.await.map_err(std::io::Error::other).and_then(|result| result) {
            warn!(target: "codex_core::session", %error, %assignment_id, "replaced delegation coverage could not be settled");
        }
    }

    async fn settlement_turn(&self) -> Option<Arc<TurnContext>> {
        self.active_turn.lock().await.as_ref().and_then(|turn| turn.task.as_ref())
            .map(|task| Arc::clone(&task.turn_context))
    }

    /// Reconcile this sender's durable follow-up links, including after restart.
    /// Never use an assignment's current/latest receipt for this operation.
    // Order exact follow-up settlement with plan publication and steering.
    async fn settle_delivered_followups(self: &Arc<Self>) {
        let coordinator = self.services.agent_control.task_coordinator();
        let (Some(store), Some(root)) = (coordinator.store(), coordinator.root_session_id()) else {
            return;
        };
        let sender = self.thread_id.to_string();
        let session = Arc::clone(self);
        let result = self.terminal_tasks.spawn(async move {
            let plan = &session.services.plan_store;
            let _publication = plan.publication_guard().await;
            let ready = store.pending_followup_settlements(&root, &sender)
                .await.map_err(std::io::Error::other)?;
            for candidate in ready {
                let _history = session.history_commit_guard().await?;
                let settlement_turn = session.settlement_turn().await;
                let Some((settlement, guard)) = store.guard_followup_settlement(&root, &sender, &candidate)
                    .await.map_err(std::io::Error::other)? else { continue; };
                if let Some(evidence) = settlement.evidence {
                    let staged = plan.stage_delivered_followup(
                        &settlement.turn_id, &settlement.call_id, &evidence,
                    ).await?;
                    let delivery = candidate::Delivery::Exact(settlement.assignment_id, settlement.attempt_id);
                    session.publish_delegation_coverage(staged, settlement_turn.as_deref().map(|turn| (turn, delivery))).await?;
                }
                // Nonqualifying immutable receipts leave the row open; a
                // newer attempt must not get another try at this old row.
                guard.commit().await.map_err(std::io::Error::other)?;
            }
            Ok::<_, std::io::Error>(())
        }).await.map_err(std::io::Error::other).and_then(|result| result);
        if let Err(error) = result {
            warn!(target: "codex_core::session", %error, "durable follow-up coverage settlement failed");
        }
    }

    /// Hold it through a plan commit, so that steering or rollback cannot replace
    /// the history a revision relies on before that revision is published.
    async fn history_commit_guard(&self) -> std::io::Result<tokio::sync::SemaphorePermit<'_>> {
        self.durable_history_commit_gate.acquire().await
            .map_err(|_| std::io::Error::other(HISTORY_GATE_CLOSED))
    }

    /// New work and a withdrawal need the accepted inputs, read under the history guard.
    pub(crate) async fn plan_scope_inputs(
        &self,
        turn_id: &str,
        quote: Option<&str>,
    ) -> std::io::Result<(tokio::sync::SemaphorePermit<'_>, crate::plan_store::PlanScopeInputs)> {
        let guard = self.history_commit_guard().await?;
        let inputs = crate::plan_store::PlanScopeInputs::for_turn(
            self.state.lock().await.history.raw_items(), turn_id, quote,
        );
        Ok((guard, inputs))
    }
}

impl UnlaunchedDispatch {
    fn settle(self) -> tokio::task::JoinHandle<std::io::Result<()>> {
        let tasks = self.session.terminal_tasks.clone();
        let in_flight = self.session.retain_tool_dispatch_commit();
        tasks.spawn(async move {
            let _in_flight = in_flight;
            let Self { session, turn_id, call_id, followup } = self;
            let store = &session.services.plan_store;
            let _publication = store.publication_guard().await;
            let _history = session.history_commit_guard().await?;
            let staged = if followup.is_some() {
                store.stage_unlaunched_followup(
                    &turn_id, &call_id,
                    FOLLOWUP_NEVER_QUEUED,
                ).await?
            } else {
                store.stage_unlaunched_delegation(
                    &turn_id, &call_id,
                    DISPATCH_FAILED_BEFORE_LAUNCH,
                ).await?.1
            };
            session.publish_delegation_coverage(staged, None).await?;
            Ok(())
        })
    }
}

/// Coverage rows this session opened for a known assignment and has not closed.
/// Cache of durable sender-bound spawn rows; rows without a binding remain parent-owned.
#[derive(Default)]
pub(crate) struct DelegationDispatches(std::sync::Mutex<Vec<DelegationDispatch>>);

#[derive(Clone)]
pub(super) struct DelegationDispatch {
    coverage_id: String,
    turn_id: String,
    call_id: String,
    assignment_id: codex_agent_task_store::AssignmentId,
    /// A terminal attempt already found not to close the row.
    examined_attempt: Option<codex_agent_task_store::AttemptId>,
}
