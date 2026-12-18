//! Each listener serializes live events with commands, including resume and replay.
//! `idle` tracks unload eligibility; this module owns retirement through settlement.

mod idle;
mod resume;

pub(crate) use self::idle::PendingThreadUnloads;
pub(super) use self::idle::supervise_unsubscribed_thread;
pub(super) use self::resume::handle_pending_thread_resume_request;

use self::idle::ThreadConnectionAdmission;
use self::idle::UnloadingState;
use self::idle::UnloadingTrigger;

use super::token_usage_replay::TokenUsageReplaySnapshot;
use super::AgentStatus;
use super::Arc;
use super::CancellationToken;
use super::CodexThread;
use super::ConnectionId;
use super::Duration;
use super::EventMsg;
use super::JSONRPCErrorError;
use super::Mutex;
use super::OutgoingMessageSender;
use super::RequestId;
use super::Result;
use super::RolloutItem;
use super::ServerNotification;
use super::ServerRequestResolvedNotification;
use super::SkillsWatcher;
use super::Thread;
use super::ThreadClosedNotification;
use super::ThreadId;
use super::ThreadListState;
use super::ThreadListenerCommand;
use super::ThreadManager;
use super::ThreadQueueRequestProcessor;
use super::ThreadScopedOutgoingMessageSender;
use super::ThreadState;
use super::ThreadStateManager;
use super::ThreadStatus;
use super::ThreadWatchManager;
use super::Turn;
use super::apply_bespoke_event_handling;
use crate::bespoke_event_handling::CommandOutputDecoder;
use super::build_legacy_api_turns_from_rollout_items;
use super::info;
use super::internal_error;
use super::invalid_request;
use super::oneshot;
use super::resolve_thread_status;
use super::thread_settings_from_config_snapshot;
use super::warn;
use codex_protocol::error::CodexErr;
use futures::FutureExt;
use futures::future::Either;
use tokio::sync::mpsc;

pub(super) const THREAD_UNLOADING_DELAY: Duration = Duration::from_secs(5 * 60);
pub(super) const THREAD_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);
pub(super) fn thread_closing_error(thread_id: ThreadId) -> JSONRPCErrorError {
    JSONRPCErrorError {
        // Desktop retries transient unloads using this message; keep every
        // admission stage on the same wire contract.
        data: Some(serde_json::json!({"reason": "threadClosing"})),
        ..invalid_request(format!(
            "thread {thread_id} is closing; retry thread/resume after the thread is closed"
        ))
    }
}

async fn release_turn_start_for_event(
    thread_state_manager: &ThreadStateManager,
    thread_id: ThreadId,
    event_turn_id: &str,
    event: &EventMsg,
    active_turn_id: Option<&str>,
) {
    let is_terminal = matches!(event, EventMsg::TurnAborted(_) | EventMsg::TurnComplete(_));
    let failed_before_start =
        matches!(event, EventMsg::Error(_)) && active_turn_id != Some(event_turn_id);
    if is_terminal || failed_before_start {
        thread_state_manager
            .release_turn_start(thread_id, event_turn_id)
            .await;
    }
}

pub(super) struct EvictionCompletion(Option<oneshot::Sender<()>>);

impl Drop for EvictionCompletion {
    fn drop(&mut self) {
        if let Some(completion) = self.0.take() {
            let _ = completion.send(());
        }
    }
}

#[derive(Clone)]
pub(super) struct ListenerTaskContext {
    pub(super) thread_queue_processor: Option<ThreadQueueRequestProcessor>,
    pub(super) thread_manager: Arc<ThreadManager>,
    pub(super) thread_state_manager: ThreadStateManager,
    pub(super) outgoing: Arc<OutgoingMessageSender>,
    pub(super) pending_thread_unloads: Arc<PendingThreadUnloads>,
    pub(super) thread_watch_manager: ThreadWatchManager,
    pub(super) thread_list_state_permit: Arc<ThreadListState>,
    pub(super) skills_watcher: Arc<SkillsWatcher>,
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum IdleThreadShutdownResult {
    ReadyForColdResume,
    Closing,
}

pub(super) enum EnsureConversationListenerResult {
    Attached,
    ConnectionClosed,
}

pub(super) async fn ensure_conversation_listener(
    listener_task_context: ListenerTaskContext,
    conversation_id: ThreadId,
    connection_id: ConnectionId,
    raw_events_enabled: bool,
) -> Result<EnsureConversationListenerResult, JSONRPCErrorError> {
    let conversation = match listener_task_context
        .thread_manager
        .get_thread(conversation_id)
        .await
    {
        Ok(conv) => conv,
        Err(_) => {
            return Err(invalid_request(format!(
                "thread not found: {conversation_id}"
            )));
        }
    };
    ensure_conversation_listener_for_instance(
        listener_task_context,
        conversation_id,
        conversation,
        connection_id,
        raw_events_enabled,
    )
    .await
}

pub(super) async fn ensure_conversation_listener_for_instance(
    listener_task_context: ListenerTaskContext,
    conversation_id: ThreadId,
    conversation: Arc<CodexThread>,
    connection_id: ConnectionId,
    raw_events_enabled: bool,
) -> Result<EnsureConversationListenerResult, JSONRPCErrorError> {
    let thread_state = match listener_task_context
        .pending_thread_unloads
        .admit_listener_connection(
            &listener_task_context.thread_state_manager,
            conversation_id,
            connection_id,
            raw_events_enabled,
        )
        .await
    {
        ThreadConnectionAdmission::Admitted(thread_state) => thread_state,
        ThreadConnectionAdmission::ConnectionClosed => {
            return Ok(EnsureConversationListenerResult::ConnectionClosed);
        }
        ThreadConnectionAdmission::ThreadClosing => {
            return Err(thread_closing_error(conversation_id));
        }
    };
    // The private history index needs input provenance even for clients that
    // did not request experimental raw notifications. Tool outputs stay off.
    conversation.request_raw_user_turn_boundaries();
    if raw_events_enabled {
        // Tell the producer a consumer exists before the listener starts, so no raw event is
        // suppressed for a subscriber that asked for them.
        conversation.request_raw_response_items();
    }
    if let Err(error) = ensure_listener_task_running(
        listener_task_context.clone(),
        conversation_id,
        conversation,
        thread_state,
    )
    .await
    {
        let _ = listener_task_context
            .thread_state_manager
            .unsubscribe_connection_from_thread(conversation_id, connection_id)
            .await;
        return Err(error);
    }
    Ok(EnsureConversationListenerResult::Attached)
}

pub(super) fn log_listener_attach_result(
    result: Result<EnsureConversationListenerResult, JSONRPCErrorError>,
    thread_id: ThreadId,
    connection_id: ConnectionId,
    thread_kind: &'static str,
) {
    match result {
        Ok(EnsureConversationListenerResult::Attached) => {}
        Ok(EnsureConversationListenerResult::ConnectionClosed) => {
            tracing::debug!(
                thread_id = %thread_id,
                connection_id = ?connection_id,
                "skipping auto-attach for closed connection"
            );
        }
        Err(err) => {
            tracing::warn!(
                "failed to attach listener for {thread_kind} {thread_id}: {message}",
                message = err.message
            );
        }
    }
}

pub(super) async fn ensure_listener_task_running(
    listener_task_context: ListenerTaskContext,
    conversation_id: ThreadId,
    conversation: Arc<CodexThread>,
    thread_state: Arc<Mutex<ThreadState>>,
) -> Result<(), JSONRPCErrorError> {
    let listener_cancellation = CancellationToken::new();
    let Some(mut unloading_state) = UnloadingState::new(
        &listener_task_context,
        conversation_id,
        THREAD_UNLOADING_DELAY,
    )
    .await
    else {
        return Err(thread_closing_error(conversation_id));
    };
    {
        let thread_state = thread_state.lock().await;
        if thread_state.listener_matches(&conversation) {
            return Ok(());
        }
    }
    let config = conversation.config().await;
    let watch_registration = listener_task_context
        .skills_watcher
        .register_thread_config(
            config.as_ref(),
            listener_task_context.thread_manager.as_ref(),
        )
        .await
        .map_err(|err| internal_error(format!("failed to register skills watcher: {err}")))?;
    let thread_settings_baseline =
        thread_settings_from_config_snapshot(&conversation.config_snapshot().await);
    let (mut listener_command_rx, listener_generation) = {
        let mut thread_state = thread_state.lock().await;
        if thread_state.listener_matches(&conversation) {
            return Ok(());
        }
        thread_state.set_listener(
            listener_cancellation.clone(),
            &conversation,
            watch_registration,
            thread_settings_baseline,
        )
    };
    let event_context = listener_task_context.clone();
    let ListenerTaskContext {
        outgoing,
        thread_manager,
        thread_state_manager,
        pending_thread_unloads,
        thread_watch_manager,
        thread_queue_processor,
        ..
    } = listener_task_context;
    let outgoing_for_task = Arc::clone(&outgoing);
    // Publication and spawn must have no intervening await: attachment cancellation
    // must not leave a registered command sender without its owning listener task.
    tokio::spawn(async move {
        unloading_state.register_listener(listener_generation).await;
        let mut shutdown_observed = false;
        let mut command_output = CommandOutputDecoder::default();
        let mut prefer_event = false;
        loop {
            tokio::select! {
                biased;
                _ = listener_cancellation.cancelled() => {
                    // Listener was superseded or the thread is being torn down.
                    break;
                }
                // Give each intake the first poll after the other wins. Resume
                // response/replay and live events still share one serial owner.
                work = next_listener_work(&mut listener_command_rx, &conversation, prefer_event) => match work {
                    ListenerWork::Command(None) => break,
                    ListenerWork::Command(Some(listener_command)) => {
                        prefer_event = true;
                        handle_thread_listener_command(
                            conversation_id,
                            &conversation,
                            &thread_state_manager,
                            &thread_state,
                            &thread_watch_manager,
                            &outgoing_for_task,
                            &pending_thread_unloads,
                            listener_command,
                        )
                        .await;
                    }
                    ListenerWork::Event(event) => {
                        prefer_event = false;
                        let event = match *event {
                            Ok(event) => event,
                            Err(err) => {
                                listener_command_rx.close();
                                if !shutdown_observed {
                                    tracing::warn!("thread.next_event() failed with: {err}");
                                    // Distinguish a stalled live consumer from agent death:
                                    // the unload below leaves resume to the durable history.
                                    if let Some(reason) = conversation.delivery_incomplete_reason() {
                                        tracing::warn!(
                                            event.name = "codex.event_channel.delivery_incomplete",
                                            thread_id = %conversation_id,
                                            reason,
                                            "thread event stream closed after incomplete live delivery; completed work remains in durable history"
                                        );
                                    }
                                    for connection_id in thread_state_manager.subscribed_connection_ids(conversation_id).await {
                                        outgoing_for_task.fail_connection_delivery(connection_id).await;
                                    }
                                }
                                // EOF follows actual terminal-producer drain on a
                                // normal shutdown. On failure, core intake is fenced;
                                // retain an exact-instance shutdown/reap owner before
                                // removing anything from the runtime registry.
                                if pending_thread_unloads.begin(conversation_id).await {
                                    unload_thread_without_subscribers(
                                        thread_manager.clone(),
                                        outgoing_for_task.clone(),
                                        pending_thread_unloads.clone(),
                                        thread_state_manager.clone(),
                                        thread_watch_manager.clone(),
                                        thread_queue_processor.clone(),
                                        conversation_id,
                                        conversation.clone(),
                                        EvictionCompletion(None),
                                    ).await;
                                }
                                break;
                            }
                        };
                        shutdown_observed |= matches!(&event.msg, EventMsg::ShutdownComplete);

                        process_thread_listener_event(
                            &event_context,
                            conversation_id,
                            &conversation,
                            &thread_state,
                            event,
                            &mut command_output,
                        ).await;
                    },
                },
                unloading_trigger = unloading_state.wait_for_unloading_trigger() => {
                    let Some(unloading_trigger) = unloading_trigger else {
                        break;
                    };
                    if !unloading_state.is_unload_eligible()
                        || matches!(&unloading_trigger, UnloadingTrigger::IdleTimeout)
                            && !unloading_state.should_unload_now()
                    {
                        continue;
                    }
                    if matches!(conversation.agent_status().await, AgentStatus::Running) {
                        unloading_state.note_thread_activity_observed();
                        continue;
                    }
                    if !pending_thread_unloads.begin(conversation_id).await {
                        continue;
                    }
                    if !unloading_state.is_unload_eligible() {
                        pending_thread_unloads.finish(&conversation_id).await;
                        continue;
                    }
                    let eviction_completion = match unloading_trigger {
                        UnloadingTrigger::IdleTimeout => EvictionCompletion(None),
                        UnloadingTrigger::LruPressure(completion) => completion,
                    };
                    listener_command_rx.close();
                    unload_thread_without_subscribers(
                        thread_manager.clone(),
                        outgoing_for_task.clone(),
                        pending_thread_unloads.clone(),
                        thread_state_manager.clone(),
                        thread_watch_manager.clone(),
                        thread_queue_processor.clone(),
                        conversation_id,
                        conversation.clone(),
                        eviction_completion,
                    )
                    .await;
                    break;
                }
            }
        }

        listener_command_rx.close();
        unloading_state.unregister().await;
        {
            let mut thread_state = thread_state.lock().await;
            if thread_state.listener_generation == listener_generation {
                thread_state.clear_listener();
            }
        }

        // A successful send transfers terminal delivery to this listener. Drain
        // even sends that reserved capacity just before close, but do not run a
        // command on a retired generation. Drop server-request completions before
        // awaiting response delivery so those callers can perform their cleanup.
        let mut rejected_resumes = Vec::new();
        while let Some(command) = listener_command_rx.recv().await {
            match command {
                ThreadListenerCommand::SendThreadResumeResponse(pending) => {
                    rejected_resumes.push(pending.request_id);
                }
                ThreadListenerCommand::ResolveServerRequest { .. } => {}
            }
        }
        for request_id in rejected_resumes {
            outgoing_for_task
                .send_error(
                    request_id,
                    internal_error(format!(
                        "thread {conversation_id} listener stopped before handling thread/resume; retry thread/resume"
                    )),
                )
                .await;
        }
    });
    Ok(())
}

enum ListenerWork {
    Command(Option<ThreadListenerCommand>),
    Event(Box<Result<codex_protocol::protocol::Event, CodexErr>>),
}

async fn next_listener_work(
    commands: &mut mpsc::Receiver<ThreadListenerCommand>,
    conversation: &CodexThread,
    prefer_event: bool,
) -> ListenerWork {
    let command = std::pin::pin!(commands.recv().map(ListenerWork::Command));
    let event = std::pin::pin!(conversation.next_event().map(|event| ListenerWork::Event(Box::new(event))));
    if prefer_event {
        match futures::future::select(event, command).await {
            Either::Left((work, _)) | Either::Right((work, _)) => work,
        }
    } else {
        match futures::future::select(command, event).await {
            Either::Left((work, _)) | Either::Right((work, _)) => work,
        }
    }
}

/// Processes one core event in the listener subscription order.
async fn process_thread_listener_event(
    context: &ListenerTaskContext,
    conversation_id: ThreadId,
    conversation: &Arc<CodexThread>,
    thread_state: &Arc<Mutex<ThreadState>>,
    event: codex_protocol::protocol::Event,
    command_output: &mut CommandOutputDecoder,
) {
    let (is_current_turn, summary_failed) = {
        let state = thread_state.lock().await;
        (
            state.is_current_summary_turn(&event.id),
            state
                .turn_summary_for(&event.id)
                .is_some_and(|summary| summary.last_error.is_some()),
        )
    };
    let queue_completed = is_current_turn && matches!(&event.msg, EventMsg::TurnComplete(_));
    // Canonical user completion follows committed recording in either
    // history mode. Reconcile custody off the listener's critical path.
    if matches!(
        &event.msg,
        EventMsg::ItemCompleted(completed)
            if matches!(&completed.item, codex_protocol::items::TurnItem::UserMessage(_))
    ) && let Some(queue) = &context.thread_queue_processor
    {
        queue.input_recorded(conversation_id);
    }
    let queue_paused = is_current_turn
        && (matches!(&event.msg, EventMsg::TurnAborted(_))
            || matches!(&event.msg, EventMsg::TurnComplete(completed)
            if completed.error.is_some())
            || queue_completed && summary_failed);
    // A terminal event is still real even when durable queue pause failed.
    // Deliver its normal notifications, but don't acknowledge a settled Stop.
    let queue_pause_error = if queue_paused && let Some(queue) = &context.thread_queue_processor {
        queue.pause(conversation_id, &event.id).await.err().map(|mut error| {
            error.message = format!(
                "turn ended, but queued prompts were not durably paused: {}",
                error.message
            );
            error
        })
    } else {
        None
    };
    let (active_turn_id, raw_events_enabled, reconciled_wait_items) = {
        let mut state = thread_state.lock().await;
        let reconciled_wait_items = state.track_current_turn_event_with_reconciled_wait_items(
            conversation_id,
            &event.id,
            &event.msg,
        );
        (
            state.open_turn_id().map(str::to_owned),
            state.experimental_raw_events,
            reconciled_wait_items,
        )
    };
    release_turn_start_for_event(
        &context.thread_state_manager,
        conversation_id,
        &event.id,
        &event.msg,
        active_turn_id.as_deref(),
    )
    .await;
    if matches!(&event.msg, EventMsg::RawResponseItem(_)) && !raw_events_enabled {
        return;
    }
    let (subscribed_connection_ids, experimental_api_connection_ids) = context
        .thread_state_manager
        .connection_ids_for_thread(conversation_id)
        .await;
    let thread_outgoing = ThreadScopedOutgoingMessageSender::new_with_experimental_api_connections(
        Arc::clone(&context.outgoing),
        subscribed_connection_ids,
        experimental_api_connection_ids,
        conversation_id,
    );
    for change in reconciled_wait_items {
        thread_outgoing
            .send_server_notification(ServerNotification::ItemCompleted(
                codex_app_server_protocol_types::ItemCompletedNotification {
                    thread_id: conversation_id.to_string(),
                    turn_id: change.turn_id,
                    completed_at_ms: chrono::Utc::now().timestamp_millis(),
                    item: change.item,
                },
            ))
            .await;
    }
    apply_bespoke_event_handling(
        event,
        conversation_id,
        Arc::clone(conversation),
        Arc::clone(&context.thread_manager),
        thread_outgoing,
        Arc::clone(thread_state),
        context.thread_watch_manager.clone(),
        Arc::clone(&context.thread_list_state_permit),
        queue_pause_error,
        command_output,
    )
    .await;
    if queue_completed
        && !queue_paused
        && let Some(queue) = &context.thread_queue_processor
    {
        queue.kick(conversation_id);
    }
}

pub(super) async fn wait_for_thread_shutdown(thread: &CodexThread) -> Result<(), CodexErr> {
    tokio::time::timeout(THREAD_SHUTDOWN_TIMEOUT, thread.wait_for_orderly_retirement())
        .await
        .map_err(|_| CodexErr::Fatal("thread retirement is still pending".to_string()))?
}

/// Rejection must leave a live retry owner, not just a stranded closing marker.
/// Only a successful settlement (or a fenced replacement) ends the retry.
pub(super) async fn retry_owned_thread_retirement<F, Fut>(thread_id: ThreadId, mut retire: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<bool, CodexErr>>,
{
    let mut retry_delay = Duration::from_secs(1);
    loop {
        match retire().await {
            Ok(retired) => return retired,
            Err(error) => {
                warn!(%thread_id, %error, "thread retirement is unconfirmed; retaining owner for retry");
            }
        }
        tokio::time::sleep(retry_delay).await;
        retry_delay = (retry_delay * 2).min(Duration::from_secs(30));
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn finish_thread_unload(
    thread_manager: &Arc<ThreadManager>,
    outgoing: &Arc<OutgoingMessageSender>,
    pending_thread_unloads: &Arc<PendingThreadUnloads>,
    thread_state_manager: &ThreadStateManager,
    thread_watch_manager: &ThreadWatchManager,
    thread_queue_processor: Option<&ThreadQueueRequestProcessor>,
    thread_id: ThreadId,
    expected_thread: &Arc<CodexThread>,
    emit_thread_closed: bool,
    allow_confirmed_loop_failure: bool,
) -> Result<bool, CodexErr> {
    thread_manager
        .retire_thread_with_cleanup(
            thread_id,
            expected_thread,
            THREAD_SHUTDOWN_TIMEOUT,
            allow_confirmed_loop_failure,
            |removed_expected, replacement_present| async move {
                // The manager retains the existing per-ID publication lease through
                // every await, including release of the old unload marker. No global
                // thread-map lock is held while consumers or transports retire.
                if !replacement_present {
                    if let Some(queue) = thread_queue_processor {
                        queue.retire_thread(thread_id).await;
                    }
                    outgoing.forget_dynamic_tool_owner(thread_id).await;
                    outgoing.cancel_requests_for_thread(thread_id, /*error*/ None).await;
                    thread_state_manager.remove_thread_state(thread_id).await;
                    let deadline = tokio::time::Instant::now()
                        + crate::outgoing_message::RESOURCE_DELIVERY_TIMEOUT;
                    let thread_id_string = thread_id.to_string();
                    if tokio::time::timeout_at(
                        deadline,
                        thread_watch_manager.remove_thread(&thread_id_string),
                    )
                    .await
                    .is_err()
                    {
                        warn!(%thread_id, "timed out retiring thread watch state");
                    }
                    if removed_expected && emit_thread_closed {
                        // The sender owns the remaining budget and records admission or
                        // failure before this exact unload marker and registry lease are released.
                        let outcome = outgoing
                            .send_terminal_broadcast_until(
                                ServerNotification::ThreadClosed(ThreadClosedNotification {
                                    thread_id: thread_id_string,
                                }),
                                deadline,
                            )
                            .await;
                        if outcome == crate::outgoing_message::TerminalBroadcastOutcome::FailedBeforeRouteSnapshot {
                            // Retirement already committed. Do not retry against a
                            // newer set of routes or undo the thread removal.
                            warn!(%thread_id, "thread closed without broadcast admission or route retirement");
                        }
                    }
                } else {
                    warn!("thread {thread_id} was replaced before teardown finalized; preserving and rearming the replacement");
                }
                pending_thread_unloads.finish(&thread_id).await;
            },
        )
        .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn unload_thread_without_subscribers(
    thread_manager: Arc<ThreadManager>,
    outgoing: Arc<OutgoingMessageSender>,
    pending_thread_unloads: Arc<PendingThreadUnloads>,
    thread_state_manager: ThreadStateManager,
    thread_watch_manager: ThreadWatchManager,
    thread_queue_processor: Option<ThreadQueueRequestProcessor>,
    thread_id: ThreadId,
    thread: Arc<CodexThread>,
    eviction_completion: EvictionCompletion,
) {
    info!("thread {thread_id} has no subscribers and is idle; shutting down");

    // Any pending app-server -> client requests for this thread can no longer be
    // answered; cancel their callbacks before shutdown/unload.
    outgoing
        .cancel_requests_for_thread(thread_id, /*error*/ None)
        .await;
    tokio::spawn(async move {
        retry_owned_thread_retirement(thread_id, || {
            finish_thread_unload(
                &thread_manager,
                &outgoing,
                &pending_thread_unloads,
                &thread_state_manager,
                &thread_watch_manager,
                thread_queue_processor.as_ref(),
                thread_id,
                &thread,
                /*emit_thread_closed*/ true,
                /*allow_confirmed_loop_failure*/ true,
            )
        })
        .await;
        drop(eviction_completion);
    });
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn shutdown_idle_thread_for_resume(
    thread_manager: &Arc<ThreadManager>,
    outgoing: &Arc<OutgoingMessageSender>,
    pending_thread_unloads: &Arc<PendingThreadUnloads>,
    thread_state_manager: &ThreadStateManager,
    thread_watch_manager: &ThreadWatchManager,
    thread_queue_processor: Option<&ThreadQueueRequestProcessor>,
    thread_id: ThreadId,
    thread: Arc<CodexThread>,
) -> IdleThreadShutdownResult {
    if !pending_thread_unloads.begin(thread_id).await {
        return IdleThreadShutdownResult::Closing;
    }
    let thread_manager = Arc::clone(thread_manager);
    let outgoing = Arc::clone(outgoing);
    let pending_thread_unloads = Arc::clone(pending_thread_unloads);
    let thread_state_manager = thread_state_manager.clone();
    let thread_watch_manager = thread_watch_manager.clone();
    let thread_queue_processor = thread_queue_processor.cloned();
    // Once the closing marker is published, shutdown and cleanup must outlive
    // cancellation of the resume request that initiated them.
    tokio::spawn(async move {
        match finish_thread_unload(
            &thread_manager,
            &outgoing,
            &pending_thread_unloads,
            &thread_state_manager,
            &thread_watch_manager,
            thread_queue_processor.as_ref(),
            thread_id,
            &thread,
            /*emit_thread_closed*/ false,
            /*allow_confirmed_loop_failure*/ false,
        )
        .await
        {
            Ok(true) => return IdleThreadShutdownResult::ReadyForColdResume,
            Ok(false) => return IdleThreadShutdownResult::Closing,
            Err(error) => {
                warn!(%thread_id, %error, "idle-resume shutdown incomplete; retaining retirement owner");
            }
        }
        outgoing
            .cancel_requests_for_thread(thread_id, /*error*/ None)
            .await;
        tokio::spawn(async move {
            retry_owned_thread_retirement(thread_id, || {
                finish_thread_unload(
                    &thread_manager,
                    &outgoing,
                    &pending_thread_unloads,
                    &thread_state_manager,
                    &thread_watch_manager,
                    thread_queue_processor.as_ref(),
                    thread_id,
                    &thread,
                    /*emit_thread_closed*/ true,
                    /*allow_confirmed_loop_failure*/ true,
                )
            })
            .await;
        });
        IdleThreadShutdownResult::Closing
    })
    .await
    .unwrap_or_else(|error| {
        warn!("idle-resume shutdown owner failed for thread {thread_id}: {error}");
        IdleThreadShutdownResult::Closing
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_thread_listener_command(
    conversation_id: ThreadId,
    conversation: &Arc<CodexThread>,
    thread_state_manager: &ThreadStateManager,
    thread_state: &Arc<Mutex<ThreadState>>,
    thread_watch_manager: &ThreadWatchManager,
    outgoing: &Arc<OutgoingMessageSender>,
    pending_thread_unloads: &Arc<PendingThreadUnloads>,
    listener_command: ThreadListenerCommand,
) {
    match listener_command {
        ThreadListenerCommand::SendThreadResumeResponse(resume_request) => {
            handle_pending_thread_resume_request(
                conversation_id,
                conversation,
                thread_state_manager,
                thread_state,
                thread_watch_manager,
                outgoing,
                pending_thread_unloads,
                *resume_request,
            )
            .await;
        }
        ThreadListenerCommand::ResolveServerRequest {
            request_id,
            completion_tx,
        } => {
            resolve_pending_server_request(
                conversation_id,
                thread_state_manager,
                outgoing,
                request_id,
            )
            .await;
            let _ = completion_tx.send(());
        }
    }
}

fn resume_listener_changed_error(conversation_id: ThreadId) -> JSONRPCErrorError {
    internal_error(format!(
        "thread {conversation_id} listener changed while composing resume response"
    ))
}

pub(crate) fn populate_thread_turns_from_history(
    thread: &mut Thread,
    items: &[RolloutItem],
    active_turn: Option<&Turn>,
) -> std::result::Result<(), String> {
    codex_rollout::ensure_rollout_source_integrity(items).map_err(|error| error.to_string())?;
    let mut turns = build_legacy_api_turns_from_rollout_items(items);
    if let Some(active_turn) = active_turn {
        merge_turn_history_with_active_turn(&mut turns, active_turn.clone());
    }
    thread.turns = turns;
    Ok(())
}

pub(super) fn populate_thread_turns_from_history_with_token_usage(
    thread: &mut Thread,
    items: &[RolloutItem],
    active_turn: Option<&Turn>,
) -> Option<TokenUsageReplaySnapshot> {
    let (mut turns, token_usage_replay) =
        super::token_usage_replay::build_turns_with_token_usage_replay(items);
    if let Some(active_turn) = active_turn {
        merge_turn_history_with_active_turn(&mut turns, active_turn.clone());
    }
    let token_usage_snapshot = token_usage_replay.into_snapshot(&turns);
    thread.turns = turns;
    token_usage_snapshot
}

pub(super) async fn resolve_pending_server_request(
    conversation_id: ThreadId,
    thread_state_manager: &ThreadStateManager,
    outgoing: &Arc<OutgoingMessageSender>,
    request_id: RequestId,
) {
    let thread_id = conversation_id.to_string();
    let subscribed_connection_ids = thread_state_manager
        .subscribed_connection_ids(conversation_id)
        .await;
    let outgoing = ThreadScopedOutgoingMessageSender::new(
        outgoing.clone(),
        subscribed_connection_ids,
        conversation_id,
    );
    outgoing
        .send_server_notification(ServerNotification::ServerRequestResolved(
            ServerRequestResolvedNotification {
                thread_id,
                request_id,
            },
        ))
        .await;
}

pub(super) fn merge_turn_history_with_active_turn(turns: &mut Vec<Turn>, active_turn: Turn) {
    turns.retain(|turn| turn.id != active_turn.id);
    turns.push(active_turn);
}

pub(super) fn set_thread_status_and_interrupt_stale_turns(
    thread: &mut Thread,
    loaded_status: ThreadStatus,
    live_turn_id: Option<&str>,
) {
    let has_live_in_progress_turn = live_turn_id.is_some();
    let loaded_status = match loaded_status {
        ThreadStatus::Active { active_flags, .. }
            if !has_live_in_progress_turn && active_flags.is_empty() =>
        {
            ThreadStatus::Idle
        }
        status => status,
    };
    let status = resolve_thread_status(loaded_status, has_live_in_progress_turn);
    super::thread_processor::normalize_thread_turns_status(&mut thread.turns, live_turn_id);
    thread.status = status;
}

