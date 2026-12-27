use super::*;
use crate::session::turn::ReliefLedger;
use crate::context::world_state::NestedAgentsMdState;
use crate::context::world_state::WorldStateSection;
use crate::rollout::instruction_turns::PriorUserTurnTracker;

pub(super) async fn thread_title_from_thread_store(live_thread: &LiveThread) -> Option<String> {
    let thread = live_thread
        .read_thread(/*include_archived*/ true, /*include_history*/ false)
        .await
        .ok()?;

    let title = thread.name.as_deref()?.trim();
    (!title.is_empty() && thread.preview.trim() != title).then(|| title.to_string())
}

// A rollback can drop the records of these notices with the turn before them.
// Keep the cold owner boundary separate: later calls and handles are live.
struct ColdRecoveryNotices(Vec<ResponseItem>);

pub(super) struct StartupRolloutFacts {
    pub(super) initial_messages: Option<Vec<EventMsg>>,
    pub(super) mailbox_communication_ids: Vec<codex_protocol::ResponseItemId>,
    pub(super) mailbox_progress: Vec<InterAgentCommunication>,
    has_prior_user_turns: bool,
    last_token_info: Option<TokenUsageInfo>,
}

impl StartupRolloutFacts {
    pub(super) fn prepare(history: &mut InitialHistory) -> Self {
        // Normalize the child's copied observations before either the initial
        // UI events or the live usage snapshot can inherit the parent's costs.
        // Keep the original attempt for recovery, including receipt-only rows.
        if let InitialHistory::Forked(items) = history {
            for item in items {
                if let RolloutItem::EventMsg(EventMsg::TokenCount(event)) = item {
                    event.usage_source = Some(model_usage::UsageSource::Inherited.as_str().to_owned());
                    if let Some(info) = event.info.as_mut() {
                        *info = info.for_fork();
                    }
                }
            }
        }
        let items = history.get_rollout_items();
        let mut initial_messages =
            (!matches!(history, InitialHistory::New | InitialHistory::Cleared)).then(Vec::new);
        let mut mailbox_communication_ids = Vec::new();
        let mut mailbox_progress = Vec::new();
        let mut prior_user_turns = PriorUserTurnTracker::default();
        let mut last_token_info = None;

        for (idx, item) in items.iter().enumerate() {
            prior_user_turns.observe(items, idx, item);
            match item {
                RolloutItem::EventMsg(event) => {
                    if let Some(initial_messages) = initial_messages.as_mut() {
                        initial_messages.push(event.clone());
                    }
                    if let EventMsg::TokenCount(event) = event
                        && let Some(info) = event.info.as_ref()
                    {
                        last_token_info = Some(info);
                    }
                }
                RolloutItem::ResponseItem(ResponseItem::AgentMessage { id: Some(id), .. }) => {
                    mailbox_communication_ids.push(id.clone());
                }
                RolloutItem::InterAgentCommunicationMetadata { trigger_turn, progress: Some((author, recipient, progress)) }
                    if matches!(items.get(idx + 1), Some(RolloutItem::ResponseItem(ResponseItem::AgentMessage {
                        id: Some(_), author: recorded_author, recipient: recorded_recipient, ..
                    })) if recorded_author == author.as_str() && recorded_recipient == recipient.as_str()) =>
                {
                    // A trailing marker without its committed payload is not an
                    // acknowledgment and must not suppress a sender's retry.
                    let mut communication = InterAgentCommunication::new(author.clone(), recipient.clone(), Vec::new(), String::new(), *trigger_turn);
                    communication.progress = Some(progress.clone());
                    mailbox_progress.push(communication);
                }
                _ => {}
            }
        }

        Self {
            initial_messages,
            mailbox_communication_ids,
            mailbox_progress,
            has_prior_user_turns: prior_user_turns.has_prior_user_turns(),
            last_token_info: last_token_info.cloned(),
        }
    }
}

/// Boundary items for a resumed rollout whose last turn never completed:
/// the interrupted-turn marker followed by the abort event the live path records.
fn unfinished_turn_boundary_items(
    rollout_items: &[RolloutItem],
    turn_context: &TurnContext,
) -> Vec<RolloutItem> {
    let Some((turn_id, start)) =
        crate::thread_manager::resumed_rollout_unfinished_turn(rollout_items)
    else {
        return Vec::new();
    };
    let mut calls = Vec::new();
    let mut results = std::collections::HashSet::new();
    for (index, item) in rollout_items.iter().enumerate().skip(start) {
        match item {
            RolloutItem::ResponseItem(
                ResponseItem::FunctionCall { call_id, .. }
                | ResponseItem::CustomToolCall { call_id, .. },
            ) => {
                calls.push(call_id.as_str());
            }
            RolloutItem::ResponseItem(ResponseItem::ToolSearchCall {
                call_id: Some(call_id),
                ..
            }) => {
                calls.push(call_id.as_str());
            }
            RolloutItem::ResponseItem(result @ (
                ResponseItem::FunctionCallOutput { call_id, .. }
                | ResponseItem::CustomToolCallOutput { call_id, .. }
                | ResponseItem::ToolSearchOutput {
                    call_id: Some(call_id),
                    ..
                }
            )) => {
                let next = match rollout_items.get(index + 1) {
                    Some(RolloutItem::ResponseItem(next)) => Some(next),
                    _ => None,
                };
                if !crate::tool_history::is_unavailable_tool_result(result, next) {
                    results.insert(call_id.as_str());
                }
            }
            _ => {}
        }
    }
    let (recovery, mut timing) = crate::context::lost_turn_recovery(rollout_items, start);
    let mut seen = std::collections::HashSet::new();
    calls.retain(|call_id| seen.insert(*call_id));
    timing.counters.tool_call_count = calls.len() as u32;
    calls.retain(|call_id| !results.contains(call_id));
    let mut items = Vec::new();
    if let Some(mut marker) = crate::tasks::unfinished_turn_history_marker(
        crate::tasks::InterruptedTurnHistoryMarker::from_config(turn_context.config.as_ref()),
        &calls,
    ) {
        if let ResponseItem::Message { content, .. } = &mut marker {
            content.push(codex_protocol::models::ContentItem::InputText { text: recovery });
        }
        items.push(RolloutItem::ResponseItem(marker));
    }
    items.push(RolloutItem::EventMsg(EventMsg::TurnAborted(
        TurnAbortedEvent {
            turn_id,
            reason: TurnAbortReason::ProcessLost,
            completed_at: None,
            duration_ms: None,
            timing: Some(Box::new(timing)),
        },
    )));
    items
}

impl Session {
    pub(super) async fn record_initial_history_with_facts(
        &self,
        conversation_history: InitialHistory,
        startup_rollout_facts: StartupRolloutFacts,
        fork_origins: DiagnosticOrigins,
    ) -> std::io::Result<()> {
        let is_subagent = {
            let mut state = self.state.lock().await;
            state.set_next_turn_is_first(!startup_rollout_facts.has_prior_user_turns);
            state.session_configuration.session_source.is_non_root_agent()
        };
        let last_token_info = startup_rollout_facts.last_token_info;
        match conversation_history {
            InitialHistory::New | InitialHistory::Cleared => {
                // Defer initial context insertion until the first real turn starts so
                // turn/start overrides can be merged before we write model-visible context.
                self.set_previous_turn_settings(/*previous_turn_settings*/ None)
                    .await;
            }
            InitialHistory::Resumed(resumed_history) => {
                let turn_context = self.new_default_turn().await.map_err(std::io::Error::other)?;
                let mut rollout_items = Arc::unwrap_or_clone(resumed_history.history);
                ReliefLedger::of(self).resume(&rollout_items);
                // The process can stop inside a turn before any completion or
                // interruption is recorded. Append the same boundary the live
                // interrupt path persists, so the model does not treat that
                // request as worked on when the user continues.
                let complete_history =
                    codex_rollout::ensure_rollout_source_integrity(&rollout_items).is_ok();
                let mut unfinished_turn_boundary = if complete_history {
                    unfinished_turn_boundary_items(&rollout_items, &turn_context)
                } else {
                    // A known gap cannot prove that a turn was unfinished.
                    Vec::new()
                };
                let marker_index = rollout_items.len();
                rollout_items.extend(unfinished_turn_boundary.iter().cloned());
                let recovery_marker = match unfinished_turn_boundary.first_mut() {
                    Some(RolloutItem::ResponseItem(marker)) => Some((marker_index, marker)),
                    _ => None,
                };
                // Even a gapped history must retain spilled receipt sources before
                // replacement prunes the ledger. Only complete histories may replay.
                let pending = self.pending_receipts_for_reconstruction().await?;
                let (previous_turn_settings, notices) = self
                    .apply_rollout_reconstruction_with_marker(
                        &turn_context,
                        &rollout_items,
                        /*invalidate_unified_exec_sessions*/ true,
                        recovery_marker,
                    )
                    .await;
                if let Some(marker @ RolloutItem::ResponseItem(_)) = unfinished_turn_boundary.first() {
                    rollout_items[marker_index] = marker.clone();
                }
                if !unfinished_turn_boundary.is_empty() {
                    self.persist_rollout_items(&unfinished_turn_boundary).await;
                }
                self.persist_rollout_items(&notices).await;
                self.expect_resumed_prompt();
                if complete_history {
                    self.reconcile_input_receipts(&rollout_items, &turn_context, pending).await?;
                } else {
                    self.send_event_raw(Event {
                        id: turn_context.sub_id.clone(),
                        msg: EventMsg::Warning(WarningEvent {
                            message: "Session history has a known gap. Unresolved input receipts were retained without replay or acknowledgement.".to_string(),
                        }),
                    }).await;
                }

                // If resuming, warn when the last recorded model differs from the current one.
                let curr: &str = turn_context.model_info.slug.as_str();
                if let Some(prev) = previous_turn_settings
                    .as_ref()
                    .map(|settings| settings.model.as_str())
                    .filter(|model| *model != curr)
                {
                    warn!(target: "codex_core::session", "resuming session with different model: previous={prev}, current={curr}");
                    // Retain the warning as a submission observation, not a new turn.
                    self.send_event_raw(
                        Event {
                            id: turn_context.sub_id.clone(),
                            msg: EventMsg::Warning(WarningEvent {
                                message: format!(
                                    "This session was recorded with model `{prev}` but is resuming with `{curr}`. \
                         Consider switching back to `{prev}` as it may affect Codex performance."
                                ),
                            }),
                        },
                    )
                    .await;
                }

                // Seed usage info from the recorded rollout so UIs can show token counts
                // immediately on resume/fork.
                if let Some(info) = last_token_info {
                    let mut state = self.state.lock().await;
                    state.set_token_info(Some(info));
                }

                // Defer seeding the session's initial context until the first turn starts so
                // turn/start overrides can be merged before we write to the rollout.
                if !is_subagent && let Err(err) = self.flush_rollout().await {
                    warn!(target: "codex_core::session", %err, "failed to flush resumed rollout");
                    self.send_event(
                        &turn_context,
                        EventMsg::Warning(WarningEvent {
                            message: format!("Could not save the resumed session history: {err}"),
                        }),
                    )
                    .await;
                }
            }
            InitialHistory::Forked(mut rollout_items) => {
                let turn_context = self.new_default_turn().await.map_err(std::io::Error::other)?;
                for rollout_item in &mut rollout_items {
                    if let RolloutItem::ResponseItem(response_item) = rollout_item {
                        Self::assign_missing_response_item_id(response_item);
                    }
                }
                let (_, notices) = self.apply_rollout_reconstruction_with_marker(
                    &turn_context,
                    &rollout_items,
                    // A fork has a new process manager, not the parent's
                    // process/control ownership. Reuse cold-resume invalidation.
                    /*invalidate_unified_exec_sessions*/ true,
                    /*recovery_marker*/ None,
                )
                .await;
                // Parent usage informs inherited context pressure, never child cost.
                if let Some(info) = last_token_info {
                    let mut state = self.state.lock().await;
                    state.set_token_info(Some(info));
                }

                // Persist the fork history with any missing item IDs assigned above
                // (the store filters which rollout items are retained).
                if !rollout_items.is_empty() {
                    self.live_thread().append_copied_items_ordered(&rollout_items, fork_origins)
                        .await
                        .map_err(std::io::Error::other)?;
                }
                self.persist_rollout_items(&notices).await;

                // Root forks finish restoring reconstructed runtime-only settings in
                // `ThreadManager` after session construction. Let that owner append the
                // single authoritative child snapshot instead of recording a provisional
                // one here as well. Non-root forks have no later reconstruction phase, so
                // they still persist their resolved settings at this boundary.
                if is_subagent {
                    self.persist_thread_settings_snapshot().await?;
                }

                // Forked threads should remain file-backed immediately after startup.
                self.try_ensure_rollout_materialized().await?;

                // Flush after seeding history and any persisted rollout copy.
                if !is_subagent {
                    self.flush_rollout().await?;
                }
            }
        }
        Ok(())
    }

    #[instrument(target = "codex_core::session",
        level = "trace",
        skip_all,
        fields(
            thread_id = %self.thread_id(),
            rollout_item_count = rollout_items.len()
        )
    )]
    pub(super) async fn apply_rollout_reconstruction(
        &self,
        turn_context: &TurnContext,
        rollout_items: &[RolloutItem],
        invalidate_unified_exec_sessions: bool,
    ) -> Option<PreviousTurnSettings> {
        let (previous_turn_settings, notices) = self.apply_rollout_reconstruction_with_marker(
            turn_context,
            rollout_items,
            invalidate_unified_exec_sessions,
            /*recovery_marker*/ None,
        )
        .await;
        self.persist_rollout_items(&notices).await;
        previous_turn_settings
    }

    /// Also returns the notices this rebuild added. The caller records them, so
    /// the next restart finds them at the same place in the prompt.
    async fn apply_rollout_reconstruction_with_marker(
        &self,
        turn_context: &TurnContext,
        rollout_items: &[RolloutItem],
        invalidate_unified_exec_sessions: bool,
        recovery_marker: Option<(usize, &mut ResponseItem)>,
    ) -> (Option<PreviousTurnSettings>, Vec<RolloutItem>) {
        let rollout_reconstruction::RolloutReconstruction {
            mut history,
            mut unrecorded_notices,
            reasoning_generations,
            reasoning_estimates,
            plan,
            plan_lineage,
            previous_turn_settings,
            reference_context_item,
            world_state_baseline,
            additional_context,
            repository_sources,
            window_number,
            first_window_id,
            previous_window_id,
            window_id,
            window_first_input,
        } = self
            .reconstruct_history_from_rollout(turn_context, rollout_items, recovery_marker)
            .await;
        if invalidate_unified_exec_sessions {
            self.services
                .unified_exec_manager
                .exclude_process_ids(rollout_reconstruction::historical_process_ids(
                    rollout_items,
                ))
                .await;
            let mut notices = Vec::new();
            if let Some(mut notice) =
                rollout_reconstruction::unified_exec_resume_invalidation(&history, rollout_items)
            {
                Self::assign_missing_response_item_id(&mut notice);
                notices.push(notice);
            }
            if let Some(notice) = rollout_reconstruction::unsettled_tool_recovery_notice(rollout_items) {
                notices.push(notice);
            }
            self.services.session_extension_data.insert(ColdRecoveryNotices(notices));
        } else if let Some(position) = history
            .iter()
            .position(crate::unified_exec::process_inventory::is_process_inventory)
        {
            // Rollback reloads persisted checkpoints, which can predate a cold
            // resume or fork. Only this owner's current snapshot may stand there.
            history.retain(|item| {
                !crate::unified_exec::process_inventory::is_process_inventory(item)
            });
            if let Some(inventory) = self
                .services
                .unified_exec_manager
                .compaction_process_inventory()
                .await
            {
                history.insert(position, inventory);
            }
        }
        if let Some(notices) = self.services.session_extension_data.get::<ColdRecoveryNotices>() {
            for notice in &notices.0 {
                // A different earlier notice stays: the provider holds it, and an
                // inherited warning may be the only surviving record of its
                // invocations.
                if !history.iter().any(|item| {
                    matches!((item, notice),
                        (ResponseItem::Message { role: old_role, content: old, .. },
                            ResponseItem::Message { role, content, .. })
                            if old_role == role && old == content)
                }) {
                    history.push(notice.clone());
                    unrecorded_notices.push(notice.clone());
                }
            }
        }
        // Keep the recorded rollout unchanged. Prepare its reconstructed history before
        // installing it, so legacy images are processed once for this resume or fork and
        // will be processed again if the rollout is reconstructed in a future session.
        // This meets image resizing requirements without modifying persisted rollouts.
        // Those cold decodes run on the bounded blocking stage, not on this task.
        let history = crate::image_preparation::prepare_response_items_async(history).await;
        super::candidate::restore_unfinished_work(self, rollout_items).await;
        self.services
            .plan_store
            .restore_reconstructed(plan, plan_lineage)
            .await;
        if let Some(source_snapshot) = world_state_baseline
            .as_ref()
            .and_then(|snapshot| snapshot.section("agents_md"))
            .or(repository_sources.as_ref())
        {
            self.services
                .agents_md_manager
                .restore_repository_snapshot(
                    &turn_context.config,
                    &turn_context.environments,
                    source_snapshot,
                )
                .await;
        }
        self.services.agents_md_manager.restore_nested(
            world_state_baseline.as_ref().and_then(|snapshot| {
                snapshot.section(<NestedAgentsMdState as WorldStateSection>::ID)
            }),
        );
        {
            let mut state = self.state.lock().await;
            state.additional_context = additional_context;
            super::rollout_persistence::checkpoint_coverage::restore(self, &history, rollout_items);
            super::input_receipts::restore_interrupted_steer_artifacts(&mut state, rollout_items);
            state.replace_history(history, reference_context_item);
            for (generation, usage) in reasoning_generations {
                state.history.restore_reasoning_generation(generation, usage.as_ref());
            }
            state.history.restore_reasoning_estimates(reasoning_estimates);
            if let Some(world_state) = world_state_baseline {
                state.history.set_world_state_baseline(world_state);
            }
            let fallback_ids = state.auto_compact_window_ids();
            let window_id = window_id.unwrap_or(fallback_ids.window_id);
            state.restore_auto_compact_window(
                window_number,
                AutoCompactWindowIds {
                    first_window_id: first_window_id.unwrap_or(window_id),
                    previous_window_id,
                    window_id,
                },
            );
            if let Some(first) = window_first_input {
                state.restore_auto_compact_window_prefill(first);
            }
            state.set_previous_turn_settings(previous_turn_settings.clone());
        }
        ReliefLedger::of(self).history_replaced();
        // Price the installed sampling view, including restored retirement pins
        // and reasoning boundaries, just like subsequent local usage updates.
        if window_first_input.is_none() && matches!(
            turn_context.config.model_auto_compact_token_limit_scope,
            AutoCompactTokenLimitScope::BodyAfterPrefix
        ) && let Some(prefix_tokens) = self.clone_history().await
            .estimate_prepared_token_count_with_base_instructions(
                &turn_context.model_info.input_modalities,
                &turn_context.base_instructions,
            )
        {
            self.set_auto_compact_window_estimated_prefill_for_scope(turn_context, prefix_tokens)
                .await;
        }
        (
            previous_turn_settings,
            unrecorded_notices.into_iter().map(RolloutItem::ResponseItem).collect(),
        )
    }
}
