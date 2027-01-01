use super::ThreadRequestProcessor;
use super::projection::build_thread_from_snapshot;
use super::projection::is_spawned_subagent;
use crate::request_processors::Arc;
use crate::request_processors::CodexThread;
use crate::request_processors::ConnectionId;
use crate::request_processors::EnsureConversationListenerResult;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::ListenerTaskContext;
use crate::request_processors::Mutex;
use crate::request_processors::Result;
use crate::request_processors::ServerNotification;
use crate::request_processors::SubscriptionKind;
use crate::request_processors::ThreadId;
use crate::request_processors::ThreadState;
use crate::request_processors::ThreadUnsubscribeParams;
use crate::request_processors::ThreadUnsubscribeResponse;
use crate::request_processors::ThreadUnsubscribeStatus;
use crate::request_processors::log_listener_attach_result;
use crate::request_processors::thread_access::parse_thread_id_for_request;
use crate::request_processors::thread_started_notification;
use crate::request_processors::warn;

impl ThreadRequestProcessor {
    pub(crate) async fn thread_unsubscribe(
        &self,
        params: ThreadUnsubscribeParams,
        connection_id: ConnectionId,
    ) -> Result<ThreadUnsubscribeResponse, JSONRPCErrorError> {
        let thread_id = parse_thread_id_for_request(&params.thread_id)?;

        if self.thread_manager.get_thread(thread_id).await.is_err() {
            self.listener_task_context().finalize_thread_teardown(thread_id).await;
            return Ok(ThreadUnsubscribeResponse {
                status: ThreadUnsubscribeStatus::NotLoaded,
            });
        };

        let was_subscribed = self
            .thread_state_manager
            .unsubscribe_connection_from_thread(thread_id, connection_id)
            .await;

        if was_subscribed && let Some(queue) = &self.thread_queue_processor {
            queue.retire_thread_connection(thread_id, connection_id).await;
        }

        let status = if was_subscribed {
            ThreadUnsubscribeStatus::Unsubscribed
        } else {
            ThreadUnsubscribeStatus::NotSubscribed
        };
        Ok(ThreadUnsubscribeResponse { status })
    }

    pub(super) fn listener_task_context(&self) -> ListenerTaskContext {
        ListenerTaskContext {
            thread_queue_processor: self.thread_queue_processor.clone(),
            thread_manager: Arc::clone(&self.thread_manager),
            thread_state_manager: self.thread_state_manager.clone(),
            outgoing: Arc::clone(&self.outgoing),
            pending_thread_unloads: Arc::clone(&self.pending_thread_unloads),
            thread_watch_manager: self.thread_watch_manager.clone(),
            thread_list_state_permit: self.thread_list_state_permit.clone(),
        }
    }

    pub(super) async fn ensure_conversation_listener(
        &self,
        conversation_id: ThreadId,
        connection_id: ConnectionId,
        raw_events_enabled: bool,
    ) -> Result<EnsureConversationListenerResult, JSONRPCErrorError> {
        crate::request_processors::thread_lifecycle::ensure_conversation_listener(
            self.listener_task_context(),
            conversation_id,
            connection_id,
            raw_events_enabled,
        )
        .await
    }

    async fn ensure_conversation_listener_for_instance(
        &self,
        conversation_id: ThreadId,
        conversation: Arc<CodexThread>,
        connection_id: ConnectionId,
        raw_events_enabled: bool,
        kind: SubscriptionKind,
    ) -> Result<EnsureConversationListenerResult, JSONRPCErrorError> {
        crate::request_processors::thread_lifecycle::ensure_conversation_listener_for_instance(
            self.listener_task_context(),
            conversation_id,
            conversation,
            connection_id,
            raw_events_enabled,
            kind,
        )
        .await
    }

    pub(super) async fn ensure_listener_task_running(
        &self,
        conversation_id: ThreadId,
        conversation: Arc<CodexThread>,
        thread_state: Arc<Mutex<ThreadState>>,
    ) -> Result<(), JSONRPCErrorError> {
        crate::request_processors::thread_lifecycle::ensure_listener_task_running(
            self.listener_task_context(),
            conversation_id,
            conversation,
            thread_state,
        )
        .await
    }

    pub(crate) async fn connection_closed(&self, connection_id: ConnectionId) {
        let thread_ids = self
            .thread_state_manager
            .remove_connection(connection_id)
            .await;

        if let Some(queue) = &self.thread_queue_processor {
            queue.retire_connection(connection_id).await;
        }

        for thread_id in thread_ids {
            if self.thread_manager.get_thread(thread_id).await.is_err() {
                // Reconcile stale app-server bookkeeping when the thread has already been
                // removed from the core manager.
                self.listener_task_context().finalize_thread_teardown(thread_id).await;
            }
        }
    }

    /// Best-effort: ensure initialized connections are subscribed to this thread.
    pub(crate) async fn try_attach_thread_listener(
        &self,
        thread_id: ThreadId,
        connection_ids: Vec<ConnectionId>,
    ) {
        let Some(thread_guard) = self
            .thread_manager
            .acquire_thread_created_thread(thread_id)
            .await
        else {
            return;
        };
        let thread = Arc::clone(thread_guard.thread());
        self.attach_created_thread_listeners(thread_id, thread, &connection_ids)
            .await;
        drop(thread_guard);
    }

    /// Handles one result from the thread-created broadcast receiver.
    ///
    /// Returns whether the receiver should remain active. Keeping the complete
    /// event policy here ensures every transport uses the same lag recovery and
    /// closed-channel behavior.
    pub(crate) async fn handle_thread_created_event(
        &self,
        event: Result<ThreadId, tokio::sync::broadcast::error::RecvError>,
        connection_ids: Vec<ConnectionId>,
    ) -> bool {
        match event {
            Ok(thread_id) => {
                self.try_attach_thread_listener(thread_id, connection_ids)
                    .await;
                true
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                warn!(target: "codex_app_server_handlers::request_processors::thread_processor",
                    skipped,
                    "thread_created receiver lagged; resyncing listeners"
                );
                self.resync_thread_listeners(connection_ids).await;
                true
            }
            Err(tokio::sync::broadcast::error::RecvError::Closed) => false,
        }
    }

    /// Reconciles loaded thread instances whose creation broadcasts were missed.
    pub(crate) async fn resync_thread_listeners(&self, connection_ids: Vec<ConnectionId>) {
        for thread_id in self.thread_manager.list_thread_created_ids().await {
            let Some(thread_guard) = self
                .thread_manager
                .acquire_thread_created_thread(thread_id)
                .await
            else {
                continue;
            };
            let thread = Arc::clone(thread_guard.thread());
            self.attach_created_thread_listeners(thread_id, thread, &connection_ids)
                .await;
            drop(thread_guard);
        }
    }


    async fn attach_created_thread_listeners(
        &self,
        thread_id: ThreadId,
        thread: Arc<CodexThread>,
        connection_ids: &[ConnectionId],
    ) {
        // Listener attachment is idempotent and must be retried for the current
        // connection set after receiver lag or a duplicate creation event.
        if !connection_ids.is_empty() {
            self.attach_thread_listeners(thread_id, Arc::clone(&thread), connection_ids)
                .await;
        }
        // Every snapshotted recipient may have disconnected before attachment.
        // Reuse an attached listener or start one to own idle unloading.
        if let Err(error) = crate::request_processors::thread_lifecycle::supervise_unsubscribed_thread(
            self.listener_task_context(),
            thread_id,
            thread,
        )
        .await
        {
            warn!(target: "codex_app_server_handlers::request_processors::thread_processor",
                "failed to supervise created thread {thread_id}: {}",
                error.message
            );
        }
    }

    async fn attach_thread_listeners(
        &self,
        thread_id: ThreadId,
        thread: Arc<CodexThread>,
        connection_ids: &[ConnectionId],
    ) {
        let config_snapshot = thread.config_snapshot().await;
        let mut loaded_thread = build_thread_from_snapshot(
            thread_id,
            thread.session_configured().session_id.to_string(),
            &config_snapshot,
            thread.rollout_path(),
            &thread,
        );
        self.thread_watch_manager
            .upsert_thread(&loaded_thread)
            .await;
        let kind = if is_spawned_subagent(&loaded_thread) {
            SubscriptionKind::Automatic
        } else {
            SubscriptionKind::Requested
        };
        if kind == SubscriptionKind::Automatic {
            let subscribed = self
                .thread_state_manager
                .subscribed_connection_ids(thread_id)
                .await;
            let new_recipients: Vec<_> = connection_ids
                .iter()
                .copied()
                .filter(|id| !subscribed.contains(id))
                .collect();
            if !new_recipients.is_empty() {
                // A spawned thread has no thread/start response to establish its
                // conversation before the listener forwards turn and item events.
                // Use the same notification lane, only for newly attached recipients.
                loaded_thread.status = self
                    .thread_watch_manager
                    .loaded_status_for_thread(&loaded_thread.id)
                    .await;
                self.outgoing
                    .send_server_notification_to_connections(
                        &new_recipients,
                        ServerNotification::ThreadStarted(thread_started_notification(
                            &mut loaded_thread,
                        )),
                    )
                    .await;
            }
        }
        let raw_events_enabled = if let Some(parent_thread_id) = config_snapshot.parent_thread_id {
            self.thread_state_manager
                .thread_state(parent_thread_id)
                .await
                .lock()
                .await
                .experimental_raw_events
        } else {
            false
        };

        for connection_id in connection_ids {
            log_listener_attach_result(
                self.ensure_conversation_listener_for_instance(
                    thread_id,
                    Arc::clone(&thread),
                    *connection_id,
                    raw_events_enabled,
                    kind,
                )
                .await,
                thread_id,
                *connection_id,
            );
        }
    }
}
