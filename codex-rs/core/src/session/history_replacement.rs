use super::*;
use crate::rollout::instruction_turns::rollback_target_turn_id;
use codex_protocol::protocol::CompactedItem;
use codex_protocol::protocol::ThreadRolledBackEvent;
use std::sync::atomic::AtomicBool;
use super::conversation_history::DURABLE_HISTORY_GATE_CLOSED;

/// What a replacement history was made from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReplacementBasis {
    /// The whole live history. Anything recorded since makes it stale.
    WholeHistory,
    /// A settled beginning of it. What was recorded since follows unchanged.
    SettledPrefix,
    /// The history before an unconfirmed early checkpoint. It takes the place of
    /// that checkpoint; what was recorded since follows unchanged.
    BeforeUnconfirmed,
}

impl ReplacementBasis {
    /// The items recorded after `source`, or `None` when `source` is no longer
    /// an exact beginning of the live history or a tool call was still open at
    /// its end: a result must never lose the call it answers.
    pub(crate) fn newer_items<'a>(
        self,
        source: &ContextManager,
        live: &'a ContextManager,
    ) -> Option<&'a [ResponseItem]> {
        if live.history_version() != source.history_version() {
            return None;
        }
        let newer = live.raw_items().strip_prefix(source.raw_items())?;
        match self {
            Self::WholeHistory => newer.is_empty().then_some(newer),
            Self::SettledPrefix | Self::BeforeUnconfirmed => {
                let start = live.raw_items().len() - newer.len();
                let pairs = crate::tool_occurrence::pairs(live.raw_items());
                let settled = newer.iter().enumerate().all(|(offset, item)| {
                    match crate::tool_occurrence::identity(item) {
                        Some((_, /*is_call*/ false, _)) => {
                            pairs[start + offset].is_some_and(|call| call >= start)
                        }
                        _ => true,
                    }
                });
                settled.then_some(newer)
            }
        }
    }
}

/// What follows a checkpoint of an earlier snapshot. Reasoning belongs to the
/// context it was written in, so it stays behind with that context, as in
/// OpenAI's own client.
pub(crate) fn kept_after_checkpoint(newer: &[ResponseItem]) -> impl Iterator<Item = &ResponseItem> {
    newer
        .iter()
        .filter(|item| !matches!(item, ResponseItem::Reasoning { .. }))
}

impl Session {
    pub(crate) async fn commit_rollback_history(
        self: &Arc<Self>,
        turn_context: &Arc<TurnContext>,
        rollback: ThreadRolledBackEvent,
        expected_turn_id: Option<&str>,
        task_start_permit: tokio::sync::OwnedSemaphorePermit,
    ) -> std::io::Result<()> {
        // Fence retained input and mail commits as well as new turn starts.
        // Validate the exact prefix that will be replayed, before appending anything.
        let commit_permit = Arc::clone(&self.durable_history_commit_gate)
            .acquire_owned()
            .await
            .map_err(|_| std::io::Error::other(DURABLE_HISTORY_GATE_CLOSED))?;
        let live_thread = self.live_thread();
        live_thread.flush().await.map_err(|err| {
            std::io::Error::other(format!("failed to flush thread persistence for rollback replay: {err}"))
        })?;
        let mut replay_items = live_thread
            .load_history(/*include_archived*/ false)
            .await
            .map_err(|err| {
                std::io::Error::other(format!("failed to load thread history for rollback replay: {err}"))
            })?
            .items;
        codex_rollout::ensure_rollout_source_integrity(&replay_items)?;
        if let Some(expected) = expected_turn_id
            && (expected.is_empty()
                || rollback_target_turn_id(&replay_items, rollback.num_turns) != Some(expected))
        {
            return Err(std::io::Error::other(
                "Cannot confirm expectedTurnId at the rollback boundary. Refresh the thread before retrying.",
            ));
        }
        let rollback_msg = EventMsg::ThreadRolledBack(rollback);
        replay_items.push(RolloutItem::EventMsg(rollback_msg.clone()));

        let session = Arc::clone(self);
        let turn_context = Arc::clone(turn_context);
        let in_flight = DurableHistoryCommitInFlight::begin(&session);
        tokio::spawn(async move {
            let _in_flight = in_flight;
            let _commit_permit = commit_permit;
            let persistence = async {
                session.persist_rollout_items_ordered(&[RolloutItem::EventMsg(rollback_msg)]).await?;
                session.live_thread().flush_durable().await.map_err(std::io::Error::other)?;
                Ok::<_, std::io::Error>(())
            }.await;
            if let Err(error) = persistence {
                // The marker may have reached storage despite a lost/failed
                // barrier. Fence later history commits until reopen reconciles
                // the authoritative rollout; never append another rollback.
                session.durable_history_commit_gate.close();
                return Err(std::io::Error::other(format!(
                    "rollback persistence is unconfirmed; live history was not published; reopen the thread before retrying: {error}"
                )));
            }
            // Publish only after the marker and its referenced payloads are durable.
            session.apply_rollout_reconstruction(
                turn_context.as_ref(), &replay_items,
            ).await;
            let token_count = session.recompute_token_usage_state(turn_context.as_ref()).await;
            // State publication is complete. A stalled event consumer must not
            // retain task admission (which shutdown also needs).
            drop(task_start_permit);
            if let Some(event) = token_count {
                session.send_token_count(turn_context.as_ref(), event).await;
            }
            Ok(())
        }).await.map_err(std::io::Error::other)?
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn replace_compacted_history(
        self: &Arc<Self>,
        turn_context: &Arc<TurnContext>,
        expected_source_history: ContextManager,
        basis: ReplacementBasis,
        items: Vec<ResponseItem>,
        (reference_context_item, world_state_baseline, fragment_digests): (
            Option<TurnContextItem>, Option<WorldStateSnapshot>, Vec<ContextFragmentDigest>,
        ),
        reason: codex_analytics::CompactionReason,
        operation: codex_protocol::protocol::CompactionOperation,
        cancellation_token: CancellationToken,
    ) -> CodexResult<()> {
        let session = Arc::clone(self);
        let turn_context = Arc::clone(turn_context);
        let write_started = Arc::new(AtomicBool::new(false));
        let writing = Arc::clone(&write_started);
        let in_flight = DurableHistoryCommitInFlight::begin(&session);
        // Like ordinary ordered history commits, compaction owns its append and
        // publication even if the requesting future is dropped.
        tokio::spawn(async move {
            let _in_flight = in_flight;
            let commit_permit = session
                .durable_history_commit_gate
                .acquire()
                .await
                .map_err(|_| {
                    CodexErr::Fatal(DURABLE_HISTORY_GATE_CLOSED.to_string())
                })?;
            let tool_history_io_permit = if turn_context.config.completed_tool_history_projection {
                Some(session.acquire_tool_history_io_permit().await?)
            } else {
                None
            };
            // Reserve the next window under the ordered commit gate, but leave
            // live metadata unchanged until its rollout record is durable.
            let (window_number, window_ids, source_history) = {
                let state = session.state.lock().await;
                let (number, ids) = state.next_auto_compact_window();
                (number, ids, state.history.clone())
            };
            if cancellation_token.is_cancelled() {
                return Err(CodexErr::TurnAborted);
            }
            // Decided under the commit gate, so nothing can be recorded between
            // this answer and the replacement.
            let newer = basis.newer_items(&expected_source_history, &source_history);
            // A finished checkpoint still describes its source when something settled was recorded
            // after it. Keep both, exactly as a checkpoint that was prepared ahead.
            let (basis, newer) = match (basis, newer) {
                (ReplacementBasis::WholeHistory, None) => (
                    ReplacementBasis::SettledPrefix,
                    ReplacementBasis::SettledPrefix.newer_items(&expected_source_history, &source_history),
                ),
                unchanged => unchanged,
            };
            let Some(newer) = newer else {
                return Err(CodexErr::InvalidRequest(
                    "Conversation history changed during remote compaction; original history was retained.".to_string(),
                ));
            };
            let mut items = items;
            let application_context = session
                .state
                .lock()
                .await
                .additional_context
                .application_context_for_replacement(&items);
            // Keep the handoff last. The durable replacement and live history
            // must contain the same policy before delivery is reconciled.
            let insertion_index = items.len().saturating_sub(1);
            items.splice(insertion_index..insertion_index, application_context);
            items.extend(kept_after_checkpoint(newer).cloned());
            let mut items = Self::assign_missing_response_item_ids(Cow::Owned(items)).into_owned();
            let source_state = serde_json::to_value(&session.state.lock().await.additional_context)
                .map_err(|error| {
                    CodexErr::Fatal(format!("failed to encode additional context: {error}"))
                })?;
            let repository_sources = world_state_baseline
                .as_ref()
                .and_then(|snapshot| snapshot.section("agents_md"))
                .cloned();
            let context_record = RolloutItem::AdditionalContextState {
                version: 1,
                turn_id: turn_context.sub_id.clone(),
                state: source_state,
                repository_sources,
            };
            // The durable records can land in different JSONL writes. Bind
            // the companion to this exact operation before rendering provenance.
            let mut operation = operation;
            let request = operation.request.as_object_mut().ok_or_else(|| {
                CodexErr::Fatal("compaction operation must be an object".into())
            })?;
            if basis == ReplacementBasis::SettledPrefix {
                request.insert(compact::provenance::PREPARED_AHEAD.into(), true.into());
            }
            request.insert("checkpoint_pair".into(), codex_rollout::RolloutRecorder::checkpoint_pair(
                &window_ids.window_id.to_string(), source_history.history_version(), &context_record,
            ).map_err(|error| CodexErr::Fatal(format!("cannot bind checkpoint context: {error}")))?);
            let provenance = compact::provenance::install(
                source_history.raw_items(),
                &mut items,
                operation,
                window_ids.window_id.to_string(),
                window_ids.previous_window_id.map(|id| id.to_string()),
                session.thread_id.to_string(),
                turn_context.sub_id.clone(),
            )?;
            Self::validate_transition_checkpoint(&turn_context, reason, &source_history, &items)?;
            let compacted_item = CompactedItem {
                replacement_history: items.clone(),
                provenance,
                window_number,
                first_window_id: window_ids.first_window_id.to_string(),
                previous_window_id: window_ids.previous_window_id.map(|id| id.to_string()),
                window_id: window_ids.window_id.to_string(),
            };
            let snapshot = if turn_context.config.completed_tool_history_projection {
                let mut snapshot = session.state.lock().await.tool_history_state();
                snapshot.retain_for_history(&items);
                Some(snapshot)
            } else {
                None
            };
            // acquire_tool_history_io_permit drained the queue while excluding
            // producers, so writer admission cannot block behind this I/O lease.
            let snapshot = if let Some(snapshot) = snapshot {
                let rollout_barrier = session.live_thread().clone();
                Some(tokio::task::spawn_blocking(move || {
                    let command = session::ToolHistoryPersistenceCommand::ReplaceSnapshot {
                        snapshot: Box::new(snapshot), rollout_barrier,
                    };
                    let retained_bytes = command.retained_bytes();
                    (command, retained_bytes)
                }).await.map_err(|error| CodexErr::Fatal(error.to_string()))?)
            } else {
                None
            };
            let mut persistence_writer = if snapshot.is_some() {
                Some(session.tool_history_persistence.writer().await)
            } else {
                None
            };
            // The old durable ledger remains a safe superset until the rollout
            // commits. Keep the worker behind this writer; rollback the reserved
            // prune if append fails, including unwinding before publication.
            let snapshot_reservation = match (persistence_writer.as_mut(), snapshot) {
                (Some(writer), Some((command, retained_bytes))) => Some(
                    writer
                        .reserve_snapshot(command, retained_bytes)
                        .map_err(|error| {
                            CodexErr::Fatal(format!(
                                "failed to reserve compacted tool history: {error}"
                            ))
                        })?,
                ),
                _ => None,
            };
            // Cancellation can stop preparation, but cannot race a durable commit.
            if cancellation_token.is_cancelled() {
                return Err(CodexErr::TurnAborted);
            }
            writing.store(true, Ordering::Relaxed);
            session
                .live_thread()
                .append_compaction_checkpoint_durable(&[
                    RolloutItem::Compacted(compacted_item),
                    context_record,
                ])
                .await
                .map_err(|error| {
                    CodexErr::Fatal(format!(
                        "compaction durability could not be confirmed; live history was not replaced, and the checkpoint may be present on disk: {error}"
                    ))
                })?;
            {
                let mut state = session.state.lock().await;
                super::rollout_persistence::checkpoint_coverage::install(&session, &items, false);
                state.replace_history(items, None);
                session.services.agents_md_manager.context_replaced();
                match basis {
                    ReplacementBasis::SettledPrefix => {
                        compact::ahead::installed(&session, source_history, state.clone_history());
                    }
                    ReplacementBasis::WholeHistory | ReplacementBasis::BeforeUnconfirmed => {
                        compact::ahead::replaced(&session);
                    }
                }
                state.restore_auto_compact_window(window_number, window_ids);
                if let (Some(turn_context_item), Some(snapshot)) =
                    (reference_context_item, world_state_baseline)
                {
                    state.stage_context_baseline(ContextBaselineCandidate::full(
                        turn_context_item,
                        snapshot,
                        fragment_digests,
                    ));
                }
                session.services.advance_planning_generation(&mut state);
                state.queue_pending_session_start_source(codex_hooks::SessionStartSource::Compact);
            }
            snapshot_reservation
                .into_iter()
                .for_each(session::ToolHistorySnapshotReservation::commit);
            // A failed later prune remains a dirty queue obligation. The old
            // persisted superset and protection markers still cover this commit.
            drop(persistence_writer);
            drop(tool_history_io_permit);
            // The waiter may already be gone. Settle the replacement estimate and
            // prefill under the same ordered owner before a later append can win.
            let token_count = session.recompute_token_usage_state(&turn_context).await;
            drop(commit_permit);
            tracing::info!(
                target: "codex_core::compact",
                {
                    event.name = "codex.compaction.checkpoint_installed",
                    thread_id = %session.thread_id,
                    turn_id = %turn_context.sub_id,
                    window_number,
                    estimate_available = token_count.is_some(),
                    cancelled = cancellation_token.is_cancelled(),
                },
                "installed durable checkpoint"
            );
            if let Some(event) = token_count {
                session.send_token_count(&turn_context, event).await;
            }
            Ok(())
        })
        .await
        .map_err(|error| {
            CodexErr::Fatal(format!("compacted history commit task failed: {error}"))
        })?
        .map_err(|error| match basis {
            // Nothing was written yet, so a prepared checkpoint is only dropped.
            ReplacementBasis::SettledPrefix if !write_started.load(Ordering::Relaxed) => {
                compact::ahead::dropped(error)
            }
            _ => error,
        })
    }
}
