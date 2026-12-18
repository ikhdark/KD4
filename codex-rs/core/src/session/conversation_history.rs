use super::*;
use crate::image_preparation::prepare_response_items;
use crate::image_preparation::response_items_need_preparation;
use crate::context_manager::missing_call_outputs;

fn response_item_needs_turn_id(item: &ResponseItem) -> bool {
    !matches!(
        item,
        ResponseItem::AdditionalTools { .. }
            | ResponseItem::ConfigurationUpdate { .. }
            | ResponseItem::CompactionTrigger { .. }
            | ResponseItem::Other
    ) && item.turn_id().is_none()
}

impl Session {
    /// Records conversation items: append to history, persist to rollout, and
    /// notify clients observing raw response items.
    pub(crate) fn prepare_conversation_items_for_history<'a>(
        &self,
        turn_context: &TurnContext,
        items: &'a [ResponseItem],
    ) -> Cow<'a, [ResponseItem]> {
        let mut items = Cow::Borrowed(items);
        let needs_image_preparation = response_items_need_preparation(&items);
        let needs_turn_id = items.iter().any(response_item_needs_turn_id);
        if needs_image_preparation || needs_turn_id {
            let items = items.to_mut();
            if needs_image_preparation {
                prepare_response_items(items);
            }
            // Most response items get their passthrough turn ID at the durable history boundary.
            if needs_turn_id {
                for item in items {
                    item.set_turn_id_if_missing(&turn_context.sub_id);
                }
            }
        }
        Self::assign_missing_response_item_ids(items)
    }

    pub(super) fn assign_missing_response_item_ids(items: Cow<'_, [ResponseItem]>) -> Cow<'_, [ResponseItem]> {
        if items
            .iter()
            .all(|item| item.id().is_some_and(|id| !id.is_empty()))
        {
            return items;
        }
        let mut items = items;
        for item in items.to_mut() {
            Self::assign_missing_response_item_id(item);
        }
        items
    }

    pub(super) fn prepare_owned_conversation_items_for_history(
        turn_id: &str,
        mut items: Vec<ResponseItem>,
    ) -> Vec<ResponseItem> {
        if response_items_need_preparation(&items) {
            prepare_response_items(&mut items);
        }
        for item in &mut items {
            item.set_turn_id_if_missing(turn_id);
        }
        Self::assign_missing_response_item_ids(Cow::Owned(items)).into_owned()
    }

    pub(super) fn assign_missing_response_item_id(item: &mut ResponseItem) {
        if item.id().is_some_and(|id| !id.is_empty()) {
            return;
        }
        let Some(prefix) = item.id_prefix() else {
            return;
        };
        item.set_id(Some(ResponseItemId::new(prefix)));
    }

    async fn record_model_visible_tool_outputs(turn_context: &TurnContext, items: &[ResponseItem]) {
        let call_ids = items.iter().filter_map(|item| match item {
            ResponseItem::FunctionCallOutput { call_id, .. }
            | ResponseItem::CustomToolCallOutput { call_id, .. } => Some(call_id.as_str()),
            ResponseItem::ToolSearchOutput {
                call_id: Some(call_id),
                ..
            } => Some(call_id.as_str()),
            _ => None,
        });
        turn_context
            .turn_timing_state
            .record_tool_outputs_model_visible(call_ids)
            .await;
    }

    #[tracing::instrument(target = "codex_core::session", level = "trace", skip_all, fields(item_count = items.len()))]
    pub(crate) async fn record_conversation_items(
        &self,
        turn_context: &TurnContext,
        items: &[ResponseItem],
    ) -> std::io::Result<()> {
        self.record_conversation_items_if_current(turn_context, items, None, None, None)
            .await
            .map(|_| ())
    }

    pub(super) async fn record_retirement_checkpoint(
        &self,
        turn_context: &TurnContext,
        checkpoint: ResponseItem,
        source: ContextManager,
        saved_tokens: i64,
        cancellation_token: &CancellationToken,
    ) -> std::io::Result<bool> {
        self.record_conversation_items_if_current(
            turn_context,
            &[checkpoint],
            None,
            Some(cancellation_token),
            Some((source, saved_tokens)),
        ).await
    }

    pub(super) async fn record_conversation_items_if_current(
        &self,
        turn_context: &TurnContext,
        items: &[ResponseItem],
        reconciled_final_epoch: Option<u64>,
        cancellation_token: Option<&CancellationToken>,
        retirement: Option<(ContextManager, i64)>,
    ) -> std::io::Result<bool> {
        let items = self.prepare_conversation_items_for_history(turn_context, items);
        let gate = Arc::clone(&self.durable_history_commit_gate).acquire_owned();
        let admitted = if let Some(token) = cancellation_token {
            tokio::select! {
                biased;
                () = token.cancelled() => return Ok(false),
                permit = gate => permit,
            }
        } else {
            gate.await
        };
        let commit_permit = match admitted {
            Ok(permit) => permit,
            Err(_) => {
                return Err(std::io::Error::other("history commit gate is closed"));
            }
        };
        let persistence_timing_guard = turn_context
            .turn_timing_state
            .begin_local_phase(TurnLocalPhase::Persistence);
        let publication_guard = if let Some(epoch) = reconciled_final_epoch {
            let Some(guard) = self.input_queue.lock_reconciled_final_publication(epoch).await else {
                return Ok(false);
            };
            Some(guard)
        } else {
            None
        };
        let retirement_savings = if let Some((source, saved)) = retirement {
            if !self.state.lock().await.history.matches_retirement_source(&source) {
                return Ok(false);
            }
            Some(saved)
        } else {
            None
        };
        if cancellation_token.is_some_and(CancellationToken::is_cancelled) {
            return Ok(false);
        }
        let session = self.self_weak.upgrade()
            .ok_or_else(|| std::io::Error::other("history commit session is unavailable"))?;
        let in_flight = DurableHistoryCommitInFlight::begin(&session);
        let truncation = turn_context.model_info.truncation_policy.into();
        let items = items.into_owned();
        // Admission is complete. The retained owner keeps both gates until
        // it publishes both the durable append and its live state update.
        let items = tokio::spawn(async move {
            let _in_flight = in_flight;
            let _permit = commit_permit;
            let _publication = publication_guard;
            let rollout_items = items.iter().cloned().map(RolloutItem::ResponseItem).collect::<Vec<_>>();
            session.persist_rollout_items_ordered(&rollout_items).await?;
            let mut state = session.state.lock().await;
            state.workflow_checkpoint.note_recorded_items(&items);
            state.record_items(items.iter(), truncation);
            if let Some(saved) = retirement_savings {
                state.proactive_retirement_rent_by_call.clear();
                state.history.discount_retired_context_tokens(saved);
            }
            Ok::<_, std::io::Error>(items)
        }).await.map_err(std::io::Error::other)??;
        Self::record_model_visible_tool_outputs(turn_context, &items).await;
        drop(persistence_timing_guard);
        self.send_raw_response_items(turn_context, &items).await;
        Ok(true)
    }

    /// Source ownership advances only with its exact admitted messages. This
    /// ordered owner survives caller cancellation, like other input commits.
    pub(crate) async fn record_additional_context_snapshot(
        self: &Arc<Self>,
        turn_context: &Arc<TurnContext>,
        values: IndexMap<String, AdditionalContextEntry>,
    ) -> std::io::Result<()> {
        let session = Arc::clone(self);
        let turn = Arc::clone(turn_context);
        session
            .durable_history_commits_in_flight
            .fetch_add(1, Ordering::AcqRel);
        let in_flight = DurableHistoryCommitInFlight {
            session: Arc::clone(&session),
        };
        tokio::spawn(async move {
            let _in_flight = in_flight;
            let _permit = session
                .durable_history_commit_gate
                .acquire()
                .await
                .map_err(|_| std::io::Error::other("history commit gate is closed"))?;
            let mut staged = {
                let state = session.state.lock().await;
                if state.additional_context.is_current(&values) {
                    return Ok(());
                }
                state.additional_context.clone()
            };
            let inputs = staged.merge(values);
            let items = inputs
                .into_iter()
                .map(ResponseItem::from)
                .collect::<Vec<_>>();
            let items = session
                .prepare_conversation_items_for_history(&turn, &items)
                .into_owned();
            let mut records = items
                .iter()
                .cloned()
                .map(RolloutItem::ResponseItem)
                .collect::<Vec<_>>();
            records.push(RolloutItem::AdditionalContextState {
                version: 1,
                turn_id: turn.sub_id.clone(),
                state: serde_json::to_value(&staged).map_err(std::io::Error::other)?,
                repository_sources: None,
            });
            session.persist_rollout_items_ordered(&records).await?;
            {
                let mut state = session.state.lock().await;
                state.record_items(items.iter(), turn.model_info.truncation_policy.into());
                state.additional_context = staged;
            }
            session.send_raw_response_items(&turn, &items).await;
            Ok(())
        })
        .await
        .map_err(std::io::Error::other)?
    }

    pub(crate) async fn record_conversation_items_durable(
        self: &Arc<Self>,
        turn_context: &Arc<TurnContext>,
        items: &[ResponseItem],
    ) -> std::io::Result<()> {
        self.record_conversation_items_committed(turn_context, items, true, (None, None), false, None)
            .await
    }

    /// Append tool relay output in canonical order without forcing a durability barrier.
    /// Terminal finalization flushes the rollout before it seals tool closure, so normal
    /// continuations do not need to pay for the same barrier after every tool batch.
    pub(crate) async fn record_conversation_items_ordered(
        self: &Arc<Self>,
        turn_context: &Arc<TurnContext>,
        items: &[ResponseItem],
    ) -> std::io::Result<()> {
        self.record_sampled_items_ordered(turn_context, items, None).await
    }

    pub(crate) async fn record_sampled_items_ordered(
        self: &Arc<Self>,
        turn_context: &Arc<TurnContext>,
        items: &[ResponseItem],
        origin: Option<DiagnosticOrigin>,
    ) -> std::io::Result<()> {
        self.record_conversation_items_committed(turn_context, items, false, (None, None), false, origin)
            .await
    }

    /// Own a completed tool response and its pending hook context before any await.
    /// Terminalization observes the same in-flight commit owner as ordered history.
    pub(crate) async fn record_tool_completion_ordered(
        self: &Arc<Self>,
        turn_context: &Arc<TurnContext>,
        call_id: &str,
        items: &[ResponseItem],
        pending_continuation_ack: Option<crate::tools::code_mode::PendingContinuationAcknowledgment>,
    ) -> std::io::Result<()> {
        self.record_conversation_items_committed(
            turn_context,
            items,
            false,
            (Some(call_id.to_owned()), pending_continuation_ack),
            false,
            None,
        )
        .await
    }

    pub(super) async fn record_conversation_items_committed(
        self: &Arc<Self>,
        turn_context: &Arc<TurnContext>,
        items: &[ResponseItem],
        wait_for_durability: bool,
        (post_tool_context_call_id, pending_continuation_ack): (
            Option<String>, Option<crate::tools::code_mode::PendingContinuationAcknowledgment>,
        ),
        anchor_steering: bool,
        sampled_origin: Option<DiagnosticOrigin>,
    ) -> std::io::Result<()> {
        codex_rollout::RolloutRecorder::validate_response_items(items)?;
        let executions = items
            .iter()
            .filter_map(|item| match item {
                ResponseItem::FunctionCallOutput { call_id, .. }
                | ResponseItem::CustomToolCallOutput { call_id, .. }
                | ResponseItem::ToolSearchOutput {
                    call_id: Some(call_id),
                    ..
                } => turn_context
                    .turn_timing_state
                    .tool_result_execution_id(call_id),
                _ => None,
            })
            .collect::<Vec<_>>();
        let persistence_timing = Arc::clone(&turn_context.turn_timing_state);
        let mut raw_items = items.to_vec();
        let session = Arc::clone(self);
        let turn_context = Arc::clone(turn_context);
        session
            .durable_history_commits_in_flight
            .fetch_add(1, Ordering::AcqRel);
        let in_flight = DurableHistoryCommitInFlight {
            session: Arc::clone(&session),
        };
        let owner_timing = Arc::clone(&persistence_timing);
        let commit = tokio::spawn(async move {
            let _in_flight = in_flight;
            let result = async {
                // Match update_plan's lock order: plan publication, history,
                // then plan state. Accepted input and its checklist changes publish together.
                let plan_publication = if anchor_steering {
                    Some(session.services.plan_store.publication_guard().await)
                } else {
                    None
                };
                let commit_permit = session
                    .durable_history_commit_gate
                    .acquire()
                    .await
                    .map_err(|_| std::io::Error::other("durable history commit gate is closed"))?;
                let turn_id = turn_context.sub_id.clone();
                let no_deferred_context = post_tool_context_call_id.is_none();
                let (commit_key, recovered_items, prepared) =
                    if conversation_items_need_blocking_history_identity(&raw_items) {
                        tokio::task::spawn_blocking(move || {
                            let key = durable_history_commit_key(&turn_id, &raw_items)?;
                            let items = if no_deferred_context {
                                Self::prepare_owned_conversation_items_for_history(&turn_id, raw_items)
                            } else {
                                raw_items
                            };
                            Ok::<_, std::io::Error>((key, items, no_deferred_context))
                        })
                        .await
                        .map_err(std::io::Error::other)??
                    } else {
                        (durable_history_commit_key(&turn_id, &raw_items)?, raw_items, false)
                    };
                raw_items = recovered_items;
                if turn_context
                    .durable_history_completed_commits
                    .lock()
                    .await
                    .contains(&commit_key)
                {
                    if let Some(ack) = pending_continuation_ack.as_ref() {
                        session.services.code_mode_service
                            .acknowledge_owner_drained_continuations(&ack.owner_key, &ack.receipts);
                    }
                    if wait_for_durability {
                        let queued = turn_context
                            .turn_timing_state
                            .queued_tool_result_executions();
                        session.flush_rollout().await?;
                        turn_context
                            .turn_timing_state
                            .record_tool_result_executions_persisted(&queued);
                    }
                    return Ok(());
                }
                if let Some(call_id) = post_tool_context_call_id.as_ref() {
                    // Keep pending context available if append fails. The commit gate
                    // serializes retries; remove it only after accepted publication.
                    raw_items.extend(
                        turn_context
                            .pending_post_tool_contexts
                            .lock()
                            .await
                            .get(call_id)
                            .map(|context| context.items.clone())
                            .unwrap_or_default(),
                    );
                }
                let turn_id = turn_context.sub_id.clone();
                if post_tool_context_call_id.is_some() {
                    codex_rollout::RolloutRecorder::validate_response_items(&raw_items)?;
                }
                let items = if prepared {
                    raw_items
                } else if conversation_items_need_blocking_history_identity(&raw_items) {
                    tokio::task::spawn_blocking(move || {
                        Self::prepare_owned_conversation_items_for_history(&turn_id, raw_items)
                    })
                    .await
                    .map_err(|err| {
                        std::io::Error::other(format!("history identity task failed: {err}"))
                    })?
                } else {
                    Self::prepare_owned_conversation_items_for_history(&turn_id, raw_items)
                };
                let persistence_timing_guard = turn_context
                    .turn_timing_state
                    .begin_local_phase(TurnLocalPhase::Persistence);
                let staged = if anchor_steering {
                    let inputs = {
                        let state = session.state.lock().await;
                        crate::plan_store::PlanScopeInputs::for_turn(
                            state.history.raw_items().iter().chain(&items),
                            &turn_context.sub_id,
                        )
                    };
                    session.services.plan_store.stage_steering(inputs).await
                        .map_err(std::io::Error::other)?
                } else {
                    None
                };
                let mut rollout_items = items
                    .iter()
                    .cloned()
                    .map(RolloutItem::ResponseItem)
                    .collect::<Vec<_>>();
                if let Some(staged) = &staged {
                    rollout_items.push(RolloutItem::ResponseItem(staged.snapshot_item()));
                }
                // Record append acceptance before a separate flush can fail. A retry
                // can then retry durability without appending the same batch again.
                if let Some(origin) = sampled_origin {
                    session.live_thread().append_sampled_items_ordered(&rollout_items, origin)
                        .await.map_err(std::io::Error::other)?;
                } else {
                    session.persist_rollout_items_ordered(&rollout_items).await?;
                }
                if let Some(staged) = staged {
                    staged.commit_published();
                }
                {
                    let mut state = session.state.lock().await;
                    state.workflow_checkpoint.note_recorded_items(&items);
                    state.record_items(
                        items.iter(),
                        turn_context.model_info.truncation_policy.into(),
                    );
                }
                turn_context
                    .durable_history_completed_commits
                    .lock()
                    .await
                    .insert(commit_key);
                if let Some(ack) = pending_continuation_ack.as_ref() {
                    session.services.code_mode_service
                        .acknowledge_owner_drained_continuations(&ack.owner_key, &ack.receipts);
                }
                if let Some(call_id) = post_tool_context_call_id.as_ref() {
                    turn_context
                        .pending_post_tool_contexts
                        .lock()
                        .await
                        .remove(call_id);
                }
                let durability_result = if wait_for_durability {
                    session.flush_rollout().await
                } else {
                    Ok(())
                };
                drop(commit_permit);
                drop(plan_publication);
                turn_context
                    .turn_timing_state
                    .record_tool_result_executions_model_visible(&executions);
                if wait_for_durability && durability_result.is_ok() {
                    turn_context
                        .turn_timing_state
                        .record_tool_result_executions_persisted(&executions);
                } else {
                    turn_context
                        .turn_timing_state
                        .record_tool_result_executions_queued(&executions);
                }
                session.send_raw_response_items(&turn_context, &items).await;
                drop(persistence_timing_guard);
                durability_result
            }
            .await;
            // The write owner survives a dropped caller, so it must also own
            // failure notification before releasing terminalization's barrier.
            if result.is_err() {
                owner_timing.record_tool_result_persistence_barrier_failed();
            }
            result
        });
        let result = commit
            .await
            .map_err(|err| std::io::Error::other(format!("durable history commit failed: {err}")))
            .and_then(|result| result);
        if result.is_err() {
            persistence_timing.record_tool_result_persistence_barrier_failed();
        }
        result
    }

    pub(crate) async fn persist_missing_call_outputs_durable(
        self: &Arc<Self>,
        turn_context: &Arc<TurnContext>,
    ) -> std::io::Result<usize> {
        let history = self.clone_history().await;
        let current_turn_items = history
            .raw_items()
            .iter()
            .filter(|item| item.turn_id() == Some(turn_context.sub_id.as_str()))
            .cloned()
            .collect::<Vec<_>>();
        let missing_outputs = missing_call_outputs(&current_turn_items);
        let output_count = missing_outputs.len();
        if output_count == 0 {
            return Ok(0);
        }

        let missing_call_ids = missing_outputs
            .iter()
            .filter_map(|item| match item {
                ResponseItem::FunctionCallOutput { call_id, .. }
                | ResponseItem::CustomToolCallOutput { call_id, .. } => Some(call_id.clone()),
                ResponseItem::ToolSearchOutput {
                    call_id: Some(call_id),
                    ..
                } => Some(call_id.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        self.services
            .unified_exec_manager
            .terminate_unpublished_processes_for_call_ids(&missing_call_ids)
            .await
            .map_err(std::io::Error::other)?;

        // Normalization can synthesize an output for any search with an ID.
        // Only a client-owned search can have an unavailable local delivery.
        let client_search_ids = current_turn_items
            .iter()
            .filter_map(|item| match item {
                ResponseItem::ToolSearchCall {
                    call_id: Some(call_id),
                    execution,
                    ..
                } if execution == "client" => Some(call_id.as_str()),
                _ => None,
            })
            .collect::<HashSet<_>>();

        // A synthetic terminal output satisfies provider call/output pairing,
        // not result availability. Reuse the host receipt recognized on resume
        // in the same durable ordered batch; never infer unknown effects from
        // tool text or synthetic response-item IDs.
        let mut missing_items = Vec::with_capacity(output_count * 2);
        for output in missing_outputs {
            let receipt = match &output {
                ResponseItem::FunctionCallOutput { call_id, .. }
                | ResponseItem::CustomToolCallOutput { call_id, .. } => Some(call_id),
                ResponseItem::ToolSearchOutput {
                    call_id: Some(call_id),
                    ..
                } if client_search_ids.contains(call_id.as_str()) => Some(call_id),
                _ => None,
            }
            .map(|call_id| crate::tools::registry::model_delivery_unavailable_receipt(call_id));
            missing_items.push(output);
            missing_items.extend(receipt);
        }
        self.record_conversation_items_durable(turn_context, &missing_items)
            .await?;
        Ok(output_count)
    }
}

fn durable_history_commit_key(turn_id: &str, items: &[ResponseItem]) -> std::io::Result<String> {
    let mut hasher = Sha256::new();
    serde_json::to_writer(crate::digest_writer::DigestWriter(&mut hasher), items)
        .map_err(std::io::Error::other)?;
    Ok(format!("{turn_id}:{}", hex::encode(hasher.finalize())))
}

const HISTORY_IDENTITY_OFFLOAD_MIN_TEXT_BYTES: usize = 48 * 1024;

fn conversation_items_need_blocking_history_identity(items: &[ResponseItem]) -> bool {
    let mut bytes = 0usize;
    for item in items {
        // Charge fixed fields and structure too, so a large batch of empty
        // or short messages still stays off the async worker.
        bytes = bytes.saturating_add(256);
        match item {
            ResponseItem::FunctionCallOutput { output, .. }
            | ResponseItem::CustomToolCallOutput { output, .. } => {
                let Some(text) = output.text_content() else { return true };
                bytes = bytes.saturating_add(text.len());
            }
            ResponseItem::Message { content, role, .. } => {
                bytes = bytes.saturating_add(role.len());
                for part in content {
                    match part {
                        ContentItem::InputText { text } | ContentItem::OutputText { text } => {
                            bytes = bytes.saturating_add(32).saturating_add(text.len());
                        }
                        _ => return true,
                    }
                }
            }
            _ => return true,
        }
        if bytes >= HISTORY_IDENTITY_OFFLOAD_MIN_TEXT_BYTES {
            return true;
        }
    }
    false
}
