use super::*;

/// Only a completed, accepted receipt can reconcile a launched delegation.
/// Abandonment releases the attempt, not the parent's original work.
fn delegation_settlement(task: &codex_agent_task_store::AgentTask) -> Option<String> {
    use codex_agent_task_store::GateStatus;

    let receipt = task.receipt.as_ref()?;
    let complete = task.current_contract_is_completed()
        && task.gates.iter().all(|gate| matches!(gate.status, GateStatus::Passed | GateStatus::Waived));
    if !complete {
        return None;
    }
    let summary = receipt.summary.trim();
    let end = summary.char_indices().nth(600).map_or(summary.len(), |(offset, _)| offset);
    Some(format!(
        "Worker assignment {} attempt {} sealed a completed receipt with all {} criteria passed. {}",
        receipt.assignment_id,
        receipt.attempt_id,
        receipt.criterion_results.len(),
        &summary[..end],
    ))
}

impl Session {
    /// Publish parent coverage before enabling a delegation effect.
    pub(crate) async fn retain_delegation_coverage(
        self: &Arc<Self>,
        turn: &TurnContext,
        call_id: &str,
    ) -> std::io::Result<Option<String>> {
        self.retain_delegation_coverage_inner(turn, call_id, false).await
    }

    pub(crate) async fn retain_typed_followup_coverage(
        self: &Arc<Self>,
        turn: &TurnContext,
        call_id: &str,
    ) -> std::io::Result<Option<String>> {
        self.retain_delegation_coverage_inner(turn, call_id, true).await
    }

    // Order durable delegation coverage with plan publication and steering.
    async fn retain_delegation_coverage_inner(
        self: &Arc<Self>,
        turn: &TurnContext,
        call_id: &str,
        native_followup: bool,
    ) -> std::io::Result<Option<String>> {
        let session = Arc::clone(self);
        let turn_id = turn.sub_id.clone();
        let call_id = call_id.to_string();
        let worker = turn.session_source.is_non_root_agent();
        let id = self.terminal_tasks.spawn(async move {
            let store = &session.services.plan_store;
            let _publication = store.publication_guard().await;
            let (_history, inputs) = session.plan_scope_inputs_for_turn(Some(&turn_id)).await?;
            // Forked root messages are not the worker's scope.
            let inputs = if worker { Default::default() } else { inputs };
            let (id, staged) = if native_followup {
                store.stage_typed_followup_coverage(&turn_id, &call_id, inputs).await?
            } else {
                store.stage_delegation_coverage(&turn_id, &call_id, inputs, /*verified_evidence*/ None).await?
            };
            if let Some(staged) = staged {
                session.persist_rollout_items_then_sync(&[
                    RolloutItem::ResponseItem(staged.snapshot_item()),
                ]).await?;
                staged.commit_published();
            }
            Ok::<_, std::io::Error>(id)
        }).await.map_err(std::io::Error::other)??;
        let _ = turn.extension_data.get_or_init(
            crate::stream_events_utils::DeferredFinalOutput::default,
        );
        Ok(Some(id))
    }

    /// Close the coverage row of a dispatch that launched no worker.
    // Order durable delegation coverage with plan publication and steering.
    pub(crate) async fn settle_unlaunched_delegation_coverage(
        self: &Arc<Self>,
        turn: &TurnContext,
        call_id: &str,
    ) -> std::io::Result<()> {
        let session = Arc::clone(self);
        let turn_id = turn.sub_id.clone();
        let call_id = call_id.to_string();
        self.terminal_tasks.spawn(async move {
            let store = &session.services.plan_store;
            let _publication = store.publication_guard().await;
            let (_history, _inputs) = session.plan_scope_inputs_for_turn(Some(&turn_id)).await?;
            let (_id, staged) = store
                .stage_unlaunched_delegation(
                    &turn_id,
                    &call_id,
                    "The dispatch returned an error before any worker launched; nothing was delegated.",
                )
                .await?;
            if let Some(staged) = staged {
                session.persist_rollout_items_then_sync(&[
                    RolloutItem::ResponseItem(staged.snapshot_item()),
                ]).await?;
                staged.commit_published();
            }
            Ok::<_, std::io::Error>(())
        }).await.map_err(std::io::Error::other)?
    }

    /// Remember which assignment a coverage row was opened for, so the row can
    /// close from that worker's own receipt.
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

    /// Close coverage rows whose worker sealed a completed receipt with every
    /// criterion passed. That receipt is the reconciliation the row asks for;
    /// leaving it to the model cost a deferred final plus bookkeeping requests.
    /// Any other outcome keeps the row open for the parent.
    // Order durable delegation coverage with plan publication and steering.
    pub(crate) async fn settle_completed_delegations(self: &Arc<Self>) {
        self.settle_delivered_followups().await;
        let Some(dispatches) = self.services.session_extension_data.get::<DelegationDispatches>() else {
            return;
        };
        let coordinator = self.services.agent_control.task_coordinator();
        let candidates = dispatches
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|dispatch| match coordinator.tracked_attempt_terminal(dispatch.assignment_id) {
                Some((_, false)) => false,
                Some((attempt, true)) => dispatch.examined_attempt != Some(attempt),
                None => dispatch.examined_attempt.is_none(),
            })
            .cloned()
            .collect::<Vec<_>>();
        for dispatch in candidates {
            let task = match coordinator.get_agent_task(dispatch.assignment_id, Some(0)).await {
                Ok(task) => task,
                Err(error) => {
                    debug!(target: "codex_core::session", %error, assignment_id = %dispatch.assignment_id, "delegation coverage left open: task unavailable");
                    continue;
                }
            };
            if !task.current_attempt.state.is_terminal() {
                continue;
            }
            if delegation_settlement(&task).is_none() {
                use codex_agent_task_store::GateStatus;

                // The sealed claim is immutable; source freshness, dependency
                // evidence and pending gates can recover on this same attempt.
                // Only cache a miss that cannot become eligible on re-observation.
                let may_settle = task.receipt.as_ref().is_some_and(|receipt| {
                    receipt.completes_current_contract(&task.assignment, &task.current_attempt)
                }) && task.gates.iter().all(|gate| {
                    matches!(gate.status, GateStatus::Passed | GateStatus::Waived | GateStatus::Pending)
                });
                if !may_settle {
                    let mut open = dispatches.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(entry) = open.iter_mut().find(|entry| entry.coverage_id == dispatch.coverage_id) {
                        entry.examined_attempt = Some(task.current_attempt.attempt_id);
                    }
                }
                continue;
            }
            let session = Arc::clone(self);
            let staged_dispatch = dispatch.clone();
            let expected_attempt = task.current_attempt.attempt_id;
            let settled = self.terminal_tasks.spawn(async move {
                let store = &session.services.plan_store;
                let _publication = store.publication_guard().await;
                let (_history, _inputs) = session
                    .plan_scope_inputs_for_turn(Some(&staged_dispatch.turn_id))
                    .await?;
                // Re-observe the exact accepted attempt after publication and
                // history waits. A superseding correction or stale source
                // must not settle the original parent's durable row.
                let observed = session.services.agent_control.task_coordinator()
                    .get_agent_task(staged_dispatch.assignment_id, Some(0))
                    .await.map_err(std::io::Error::other)?;
                if observed.current_attempt.attempt_id != expected_attempt {
                    return Ok(false);
                }
                let Some(evidence) = delegation_settlement(&observed) else {
                    return Ok(false);
                };
                let (_id, staged) = store
                    .stage_delegation_coverage(
                        &staged_dispatch.turn_id,
                        &staged_dispatch.call_id,
                        Default::default(),
                        Some(&evidence),
                    )
                    .await?;
                if let Some(staged) = staged {
                    session.persist_rollout_items_then_sync(&[
                        RolloutItem::ResponseItem(staged.snapshot_item()),
                    ]).await?;
                    staged.commit_published();
                }
                Ok::<_, std::io::Error>(true)
            }).await.map_err(std::io::Error::other).and_then(|result| result);
            match settled {
                Ok(false) => {}
                Ok(true) => dispatches
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .retain(|entry| entry.coverage_id != dispatch.coverage_id),
                Err(error) => warn!(target: "codex_core::session", %error, "completed delegation coverage could not be settled"),
            }
        }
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
            for settlement in ready {
                if let Some(evidence) = settlement.evidence {
                    // Restore the sender's plan as of the original delegated turn.
                    let (_history, _inputs) = session
                        .plan_scope_inputs_for_turn(Some(&settlement.turn_id)).await?;
                    if let Some(staged) = plan.stage_delivered_followup(
                        &settlement.turn_id, &settlement.call_id, &evidence,
                    ).await? {
                        session.persist_rollout_items_then_sync(&[
                            RolloutItem::ResponseItem(staged.snapshot_item()),
                        ]).await?;
                        staged.commit_published();
                    }
                }
                // Nonqualifying immutable receipts leave the row open; a
                // newer attempt must not get another try at this old row.
                store.mark_followup_reviewed(&root, &sender, &settlement.message_id)
                    .await.map_err(std::io::Error::other)?;
            }
            Ok::<_, std::io::Error>(())
        }).await.map_err(std::io::Error::other).and_then(|result| result);
        if let Err(error) = result {
            warn!(target: "codex_core::session", %error, "durable follow-up coverage settlement failed");
        }
    }

    /// Pinning and scope retirement need input provenance. Hold the existing history
    /// gate through the plan commit so steering/rollback cannot replace the
    /// authorization boundary between checking it and publishing the revision.
    pub(crate) async fn plan_scope_inputs(
        &self,
    ) -> std::io::Result<(tokio::sync::SemaphorePermit<'_>, crate::plan_store::PlanScopeInputs)> {
        self.plan_scope_inputs_for_turn(None).await
    }

    pub(crate) async fn plan_scope_inputs_for_turn(
        &self,
        turn_id: Option<&str>,
    ) -> std::io::Result<(tokio::sync::SemaphorePermit<'_>, crate::plan_store::PlanScopeInputs)> {
        let guard = self.durable_history_commit_gate.acquire().await
            .map_err(|_| std::io::Error::other("history commit gate is closed"))?;
        let mut inputs = {
            let state = self.state.lock().await;
            let items = state.history.raw_items();
            match turn_id {
                Some(turn_id) => crate::plan_store::PlanScopeInputs::for_turn(items, turn_id),
                None => crate::plan_store::PlanScopeInputs::from_history(items),
            }
        };
        self.services.plan_store.include_retained_input_sources(&mut inputs).await;
        Ok((guard, inputs))
    }
}
