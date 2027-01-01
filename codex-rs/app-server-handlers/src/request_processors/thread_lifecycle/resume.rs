//! Publishes the loaded-thread snapshot and joins its ordered listener stream.
use super::idle::PendingThreadUnloads;
use super::idle::ThreadConnectionAdmission;
use crate::request_processors::thread_processor::projection::set_thread_status_and_interrupt_stale_turns;
use super::thread_closing_error;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use crate::request_processors::AgentStatus;
use crate::request_processors::Arc;
use crate::request_processors::CodexThread;
use crate::request_processors::ConnectionRequestId;
use crate::request_processors::Mutex;
use crate::request_processors::OutgoingMessageSender;
use crate::request_processors::SortDirection;
use crate::request_processors::ThreadConfigSnapshot;
use crate::request_processors::ThreadId;
use crate::request_processors::ThreadResumeResponse;
use crate::request_processors::ThreadState;
use crate::request_processors::ThreadStateManager;
use crate::request_processors::ThreadWatchManager;
use crate::request_processors::TurnItemsView;
use crate::request_processors::internal_error;
use crate::request_processors::oneshot;
use crate::request_processors::send_thread_token_usage_update_to_connection;
use crate::request_processors::thread_processor::build_thread_resume_initial_turns_page;
use crate::request_processors::thread_processor::finish_indexed_turns_page;
use crate::request_processors::thread_response_active_permission_profile;
use crate::request_processors::token_usage_replay::TokenUsageReplaySnapshot;

pub(in crate::request_processors) fn history_task_failed(error: &impl std::fmt::Display) -> String {
    format!("thread resume history task failed: {error}")
}

/// Lets the request start the resume again, because this listener can no longer answer it.
pub(super) async fn hand_back_resume(
    outgoing: &OutgoingMessageSender,
    thread_id: ThreadId,
    request_id: ConnectionRequestId,
    hand_back: oneshot::Sender<()>,
) {
    if hand_back.send(()).is_err() {
        outgoing.send_error(request_id, thread_closing_error(thread_id)).await;
    }
}

#[allow(clippy::too_many_arguments)]
#[expect(
    clippy::await_holding_invalid_type,
    reason = "Retain the listener generation guard through the live-connection claim and response enqueue"
)]
pub(in crate::request_processors) async fn handle_pending_thread_resume_request(
    conversation_id: ThreadId,
    conversation: &Arc<CodexThread>,
    thread_state_manager: &ThreadStateManager,
    thread_state: &Arc<Mutex<ThreadState>>,
    thread_watch_manager: &ThreadWatchManager,
    outgoing: &Arc<OutgoingMessageSender>,
    pending_thread_unloads: &Arc<PendingThreadUnloads>,
    pending: crate::thread_state::PendingThreadResumeRequest,
    command_output: &crate::bespoke_event_handling::CommandOutputDecoder,
) {
    let needs_stream_prefix = !thread_state_manager
        .subscribed_connection_ids(conversation_id)
        .await
        .contains(&pending.request_id.connection_id);
    let snapshot = |state: &ThreadState| {
        let mut prefix = state.active_stream_replay();
        command_output.append_display_tail(state, &mut prefix);
        prefix
    };
    let mut stream_prefix = None;
    let mut resume_turns = None;
    let mut listener_usage = None;
    let mut indexed_initial_page = None;
    let history_items = pending.history_items;
    let (history_items, prepared) = if let Some(history_items) = history_items {
        let (needs_index, needs_current_history) = {
            let state = thread_state.lock().await;
            state.resume_history_preparation_needs()
        };
        match tokio::task::spawn_blocking(move || {
            let prepared = crate::thread_state::ThreadState::prepare_resume_history(
                &history_items,
                needs_index,
                needs_current_history,
            );
            (Some(history_items), Some(prepared))
        })
        .await
        {
            Ok(result) => result,
            Err(error) => {
                outgoing
                    .send_error(
                        pending.request_id,
                        internal_error(history_task_failed(&error)),
                    )
                    .await;
                return;
            }
        }
    } else {
        (None, None)
    };
    let active_turn = {
        let mut state = thread_state.lock().await;
        if state.listener_generation != pending.listener_generation
            || state.listener_command_tx().is_none()
        {
            None
        } else {
            let seeded = match prepared {
                Some(Ok(prepared)) => state.seed_resume_history_for_listener(
                    prepared,
                    pending.listener_generation,
                    pending.history_generation,
                ),
                Some(Err(error)) if pending.include_turns || pending.initial_turns_page.is_some() => {
                    drop(state);
                    outgoing.send_error(pending.request_id, internal_error(error.to_string())).await;
                    return;
                }
                Some(Err(_)) => true,
                None => state.resume_history_is_seeded_for_current_listener(),
            };
            if seeded {
                if needs_stream_prefix {
                    stream_prefix = Some(snapshot(&state));
                }
                Some(state.active_turn_snapshot())
            } else {
                None
            }
        }
    };
    let Some(active_turn) = active_turn else {
        hand_back_resume(outgoing, conversation_id, pending.request_id, pending.hand_back).await;
        return;
    };
    // This listener answers from here on.
    drop(pending.hand_back);
    let history_items = history_items.unwrap_or_default();
    let listener_has_live_in_progress_turn;
    {
        // No listener event can interleave this capture and subscription commit.
        // The index preserves completed turns/items that active-prefix replay omits.
        let state = thread_state.lock().await;
        listener_has_live_in_progress_turn = state.has_live_in_progress_turn();
        if pending.include_turns {
            listener_usage = state.listener_usage();
            resume_turns = state.resume_turns_snapshot(usize::MAX, SortDirection::Asc, TurnItemsView::Full)
                .map(|page| page.turns);
        } else if let Some(params) = pending.initial_turns_page.as_ref() {
            listener_usage = state.listener_usage().or_else(|| state.indexed_usage());
            indexed_initial_page = state.resume_turns_snapshot(
                crate::request_processors::thread_processor::thread_page_size(params.limit),
                params.sort_direction.unwrap_or(SortDirection::Desc),
                params.items_view.unwrap_or(TurnItemsView::Summary),
            );
        }
    }
    if (pending.include_turns && resume_turns.is_none())
        || (pending.initial_turns_page.is_some() && !pending.include_turns && indexed_initial_page.is_none())
    {
        outgoing.send_error(pending.request_id, internal_error("thread resume history index is unavailable or has partial source integrity".to_string())).await;
        return;
    }
    tracing::debug!(target: "codex_app_server_handlers::request_processors::thread_lifecycle",
        thread_id = %conversation_id,
        request_id = ?pending.request_id,
        active_turn_present = active_turn.is_some(),
        active_turn_id = ?active_turn.as_ref().map(|turn| turn.id.as_str()),
        active_turn_status = ?active_turn.as_ref().map(|turn| &turn.status),
        "composing running thread resume response"
    );
    // A listener-observed start remains live at this event boundary until that
    // listener consumes its terminal. Only persisted-only snapshots need core's
    // matching current-turn identity to distinguish them from interrupted history.
    let core_running = matches!(conversation.agent_status().await, AgentStatus::Running);
    let core_turn_id = conversation.active_turn_id().await;
    let has_live_in_progress_turn = listener_has_live_in_progress_turn
        || core_running && core_turn_id.as_deref() == active_turn.as_ref().map(|turn| turn.id.as_str());
    let live_turn_id = has_live_in_progress_turn
        .then(|| active_turn.as_ref().map(|turn| turn.id.clone()))
        .flatten();
    // Prefixes contain only events consumed by this listener generation and
    // are reset when its producer changes. Core may already be finished while
    // its terminal event is still queued: retain the listener-consistent prefix
    // until that terminal event is consumed, not merely until core becomes idle.

    let request_id = pending.request_id;
    let connection_id = request_id.connection_id;
    let thread = pending.thread_summary;
    let listener_usage = listener_usage.map(|(turn_id, info)| TokenUsageReplaySnapshot { turn_id, info });
    let (mut thread, token_usage_snapshot) = if let Some(turns) = resume_turns {
        // The live index already owns the response payloads. Reconstruct
        // only identities for historical token attribution, not a second
        // complete collection of command, message, and tool payloads.
        match tokio::task::spawn_blocking(move || {
            let mut thread = thread;
            let usage = listener_usage.or_else(|| {
                crate::request_processors::token_usage_replay::snapshot_from_history(&history_items, &turns)
            });
            thread.turns = turns;
            (thread, usage)
        })
        .await
        {
            Ok(result) => result,
            Err(error) => {
                outgoing
                    .send_error(
                        request_id,
                        internal_error(history_task_failed(&error)),
                    )
                    .await;
                return;
            }
        }
    } else {
        (thread, listener_usage)
    };

    let thread_status = thread_watch_manager
        .loaded_status_for_thread(&thread.id)
        .await;

    set_thread_status_and_interrupt_stale_turns(
        &mut thread,
        thread_status,
        live_turn_id.as_deref(),
    );
    let initial_turns_page = match indexed_initial_page {
        Some(page) => finish_indexed_turns_page(page, live_turn_id.as_deref()).map(Into::into).map(Some),
        None => pending.initial_turns_page.as_ref()
            .map(|params| build_thread_resume_initial_turns_page(&thread.turns, params))
            .transpose(),
    };
    let initial_turns_page = match initial_turns_page {
        Ok(page) => page,
        Err(error) => {
            outgoing.send_error(request_id, error).await;
            return;
        }
    };
    // A settings submission can be applied and published while the RPC
    // reads history, before this connection joins the subscriber set.
    let config_snapshot = conversation.config_snapshot().await;
    crate::request_processors::thread_processor::apply_live_subagent_model(&mut thread, &config_snapshot);
    let reasoning_effort = conversation.selected_reasoning_effort(&config_snapshot).await;
    let cwd = config_snapshot.cwd().clone();
    thread.cwd.clone_from(&cwd);
    let ThreadConfigSnapshot {
        model,
        service_tier,
        approval_policy,
        active_permission_profile,
        workspace_roots,
        originator,
        ..
    } = config_snapshot;
    let instruction_sources = conversation.instruction_source_paths().await;
    let active_permission_profile =
        thread_response_active_permission_profile(active_permission_profile);
    let session_id = conversation.session_configured().session_id.to_string();
    thread.session_id = session_id;

    let response = ThreadResumeResponse {
        thread,
        model,
        model_provider: OPENAI_PROVIDER_ID.to_string(),
        service_tier,
        cwd,
        runtime_workspace_roots: workspace_roots,
        instruction_sources,
        approval_policy: approval_policy.into(),
        approvals_reviewer: codex_app_server_protocol_types::ApprovalsReviewer::User,
        sandbox: None,
        permission_profile: codex_protocol::models::PermissionProfile::Disabled,
        active_permission_profile,
        reasoning_effort,
        initial_turns_page: initial_turns_page.map(crate::request_processors::thread_processor::omit_initial_turn_timing),
    };
    let committed = outgoing
        .send_resume_response_with_commit(
            request_id,
            response,
            originator,
            pending.dynamic_tool_executor.then_some(conversation_id),
            async {
                match pending_thread_unloads
                    .prepare_resume_connection(
                        thread_state_manager,
                        conversation_id,
                        connection_id,
                        thread_state,
                        pending.listener_generation,
                    )
                    .await?
                {
                    ThreadConnectionAdmission::Admitted(publish) => {
                        // Membership may change while preparing the response. Only
                        // the actual insert can distinguish join from refresh.
                        let prefix = &mut stream_prefix;
                        Ok(Some(move || {
                            let guards = publish();
                            if !guards.2.newly_subscribed {
                                *prefix = None;
                            } else if prefix.is_none() {
                                *prefix = Some(snapshot(&guards.1));
                            }
                            guards
                        }))
                    }
                    ThreadConnectionAdmission::ThreadClosing => {
                        Err(thread_closing_error(conversation_id))
                    }
                    ThreadConnectionAdmission::ConnectionClosed => {
                        tracing::debug!(target: "codex_app_server_handlers::request_processors::thread_lifecycle",
                            thread_id = %conversation_id,
                            connection_id = ?connection_id,
                            "skipping running thread resume for closed connection"
                        );
                        Ok(None)
                    }
                }
            },
        )
        .await;
    if !committed {
        return;
    }
    (pending.on_subscribed)();
    // Still on the listener command owner: enqueue the active prefix before
    // consuming any future suffix. These are live starts/deltas, not completed
    // history items. Existing subscribers already own their prefix.
    if let Some(prefix) = stream_prefix {
        for notification in prefix {
            outgoing
                .send_server_notification_to_connections(&[connection_id], notification)
                .await;
        }
    }
    // Match cold resume: metadata-only resume should attach the listener without
    // paying the cost of turn reconstruction for historical usage replay.
    if let Some(token_usage_snapshot) = token_usage_snapshot {
        // Rejoining a loaded thread has the same UI contract as a cold resume, but
        // keeps the usage and its owner from the same loaded history snapshot.
        send_thread_token_usage_update_to_connection(
            outgoing,
            connection_id,
            conversation_id,
            token_usage_snapshot,
        )
        .await;
    }
    // The resume response may already be on the wire. The replay owner
    // retires a stalled route rather than retrying a partial publication.
    let _ = outgoing
        .replay_requests_to_connection_for_thread(
            connection_id,
            conversation_id,
        )
        .await;
}
