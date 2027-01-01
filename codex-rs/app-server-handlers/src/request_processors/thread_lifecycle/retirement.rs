//! Owns retiring a loaded thread until its cleanup has settled.

use codex_protocol::error::CodexErr;

use super::ListenerTaskContext;
use super::idle::PendingThreadUnloads;
use super::super::Arc;
use super::super::CodexThread;
use codex_core::IdleAgentUnload;
use super::super::Duration;
use super::super::OutgoingMessageSender;
use super::super::Result;
use super::super::ServerNotification;
use super::super::ThreadClosedNotification;
use super::super::ThreadId;
use super::super::ThreadManager;
use super::super::ThreadQueueRequestProcessor;
use super::super::ThreadStateManager;
use super::super::ThreadWatchManager;
use super::super::info;
use super::super::oneshot;
use super::super::warn;

pub(in crate::request_processors) const THREAD_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

pub(in crate::request_processors) struct EvictionCompletion(pub(super) Option<oneshot::Sender<()>>);

impl Drop for EvictionCompletion {
    fn drop(&mut self) {
        if let Some(completion) = self.0.take() {
            let _ = completion.send(());
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(in crate::request_processors) enum IdleThreadShutdownResult {
    ReadyForColdResume,
    Closing,
}

pub(in crate::request_processors) async fn wait_for_thread_shutdown(thread: &CodexThread) -> Result<(), CodexErr> {
    tokio::time::timeout(THREAD_SHUTDOWN_TIMEOUT, thread.wait_for_orderly_retirement())
        .await
        .map_err(|_| CodexErr::Fatal("thread retirement is still pending".to_string()))?
}

/// Rejection must leave a live retry owner, not just a stranded closing marker.
/// Only a successful settlement (or a fenced replacement) ends the retry.
pub(in crate::request_processors) async fn retry_owned_thread_retirement<F, Fut>(thread_id: ThreadId, mut retire: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<bool, CodexErr>>,
{
    let mut retry_delay = Duration::from_secs(1);
    loop {
        match retire().await {
            Ok(retired) => return retired,
            Err(error) => {
                warn!(target: super::LOG_TARGET, %thread_id, %error, "thread retirement is unconfirmed; retaining owner for retry");
            }
        }
        tokio::time::sleep(retry_delay).await;
        retry_delay = (retry_delay * 2).min(Duration::from_secs(30));
    }
}

/// Clears what app-server keeps for an ID without a loaded thread. The caller holds the
/// registry lease that keeps a replacement out. Returns the deadline of the status update,
/// which also bounds a closing broadcast.
pub(in crate::request_processors) async fn clear_retired_thread_state(
    outgoing: &OutgoingMessageSender,
    thread_state_manager: &ThreadStateManager,
    thread_watch_manager: &ThreadWatchManager,
    thread_queue_processor: Option<&ThreadQueueRequestProcessor>,
    thread_id: ThreadId,
    deleted: bool,
) -> tokio::time::Instant {
    if let Some(queue) = thread_queue_processor {
        if deleted {
            queue.retire_deleted_thread(thread_id).await;
        } else {
            queue.retire_thread(thread_id).await;
        }
    }
    outgoing.forget_dynamic_tool_owner(thread_id).await;
    outgoing.cancel_requests_for_thread(thread_id, /*error*/ None).await;
    thread_state_manager.remove_thread_state(thread_id).await;
    let deadline = tokio::time::Instant::now() + crate::outgoing_message::RESOURCE_DELIVERY_TIMEOUT;
    if tokio::time::timeout_at(
        deadline,
        thread_watch_manager.remove_thread(&thread_id.to_string()),
    )
    .await
    .is_err()
    {
        warn!(target: super::LOG_TARGET, %thread_id, "timed out retiring thread watch state");
    }
    deadline
}

#[allow(clippy::too_many_arguments)]
pub(in crate::request_processors) async fn finish_thread_unload(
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
                    let deadline = clear_retired_thread_state(
                        outgoing,
                        thread_state_manager,
                        thread_watch_manager,
                        thread_queue_processor,
                        thread_id,
                        /*deleted*/ false,
                    )
                    .await;
                    if removed_expected && emit_thread_closed {
                        // The sender owns the remaining budget and records admission or
                        // failure before this exact unload marker and registry lease are released.
                        let outcome = outgoing
                            .send_terminal_broadcast_until(
                                ServerNotification::ThreadClosed(ThreadClosedNotification {
                                    thread_id: thread_id.to_string(),
                                }),
                                deadline,
                            )
                            .await;
                        if outcome == crate::outgoing_message::TerminalBroadcastOutcome::FailedBeforeRouteSnapshot {
                            // Retirement already committed. Do not retry against a
                            // newer set of routes or undo the thread removal.
                            warn!(target: super::LOG_TARGET, %thread_id, "thread closed without broadcast admission or route retirement");
                        }
                    }
                } else {
                    warn!(target: super::LOG_TARGET, "thread {thread_id} was replaced before teardown finalized; preserving and rearming the replacement");
                }
                pending_thread_unloads.finish(&thread_id).await;
            },
        )
        .await
}

#[allow(clippy::too_many_arguments)]
pub(in crate::request_processors) async fn unload_thread_without_subscribers(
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
    info!(target: super::LOG_TARGET, "thread {thread_id} has no subscribers and is idle; shutting down");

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

/// Hands an idle agent to its residency owner. The caller has published the unload marker, and
/// its listener keeps running, because the owner may keep the agent.
pub(super) fn unload_resident_agent(
    context: ListenerTaskContext,
    thread_id: ThreadId,
    thread: Arc<CodexThread>,
) {
    tokio::spawn(async move {
        if thread.unload_idle_agent().await == IdleAgentUnload::Kept {
            context.pending_thread_unloads.finish(&thread_id).await;
            // A listener that ended under the marker left its cleanup to this task.
            if thread.is_running() || !context.pending_thread_unloads.begin(thread_id).await {
                return;
            }
        }
        unload_thread_without_subscribers(
            context.thread_manager,
            context.outgoing,
            context.pending_thread_unloads,
            context.thread_state_manager,
            context.thread_watch_manager,
            context.thread_queue_processor,
            thread_id,
            thread,
            EvictionCompletion(None),
        )
        .await;
    });
}

#[allow(clippy::too_many_arguments)]
pub(in crate::request_processors) async fn shutdown_idle_thread_for_resume(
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
                warn!(target: super::LOG_TARGET, %thread_id, %error, "idle-resume shutdown incomplete; retaining retirement owner");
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
        warn!(target: super::LOG_TARGET, "idle-resume shutdown owner failed for thread {thread_id}: {error}");
        IdleThreadShutdownResult::Closing
    })
}
