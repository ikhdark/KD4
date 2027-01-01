mod publication;

use super::ClientRequestResult;
use super::ConnectionId;
use super::OutgoingMessageSender;
use super::ThreadScopedOutgoingMessageSender;
use super::remove_index_value;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::Result;
use codex_app_server_protocol_types::ServerRequest;
use codex_protocol::ThreadId;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::error_code::internal_error;
use crate::server_request_error::ALL_AUTHORIZED_CONNECTIONS_DISCONNECTED_ERROR;
use crate::server_request_error::turn_transition_error;

#[derive(Default)]
pub(super) struct PendingCallbackRegistry {
    entries: HashMap<RequestId, PendingCallbackEntry>,
    requests_by_connection: HashMap<ConnectionId, HashSet<RequestId>>,
    requests_by_thread: HashMap<ThreadId, HashSet<RequestId>>,
    /// Threads whose client is away and expected back, until it opens them again.
    awaited_threads: HashSet<ThreadId>,
}

impl PendingCallbackRegistry {
    fn insert(&mut self, id: RequestId, entry: PendingCallbackEntry) {
        for &connection_id in &entry.connection_ids {
            self.requests_by_connection.entry(connection_id).or_default().insert(id.clone());
        }
        if let Some(thread_id) = entry.thread_id {
            self.requests_by_thread.entry(thread_id).or_default().insert(id.clone());
        }
        self.entries.insert(id, entry);
    }

    fn get(&self, id: &RequestId) -> Option<&PendingCallbackEntry> {
        self.entries.get(id)
    }

    fn remove_entry(&mut self, request_id: &RequestId) -> Option<(RequestId, PendingCallbackEntry)> {
        let (id, entry) = self.entries.remove_entry(request_id)?;
        for connection_id in &entry.connection_ids {
            remove_index_value(&mut self.requests_by_connection, connection_id, &id);
        }
        if let Some(thread_id) = &entry.thread_id {
            remove_index_value(&mut self.requests_by_thread, thread_id, &id);
        }
        Some((id, entry))
    }

    fn remove(&mut self, id: &RequestId) -> Option<PendingCallbackEntry> {
        self.remove_entry(id).map(|(_, entry)| entry)
    }

    /// Returns the requests that nobody can answer any more. Those of an awaited thread stay, so
    /// that its next `thread/resume` shows them again.
    fn remove_connection(&mut self, connection_id: ConnectionId) -> Vec<PendingCallbackEntry> {
        let mut orphaned = Vec::new();
        if let Some(ids) = self.requests_by_connection.remove(&connection_id) {
            for id in ids {
                let Some(entry) = self.entries.get_mut(&id) else { continue };
                entry.delivered_connection_ids.remove(&connection_id);
                entry.publication_fences.remove(&connection_id);
                entry.connection_ids.remove(&connection_id);
                if !entry.connection_ids.is_empty() {
                    continue;
                }
                if entry.can_wait_for_client()
                    && entry.thread_id.is_some_and(|id| self.awaited_threads.contains(&id))
                {
                    entry.waits_for_client = true;
                } else if let Some(entry) = self.remove(&id) {
                    orphaned.push(entry);
                }
            }
        }
        orphaned
    }

    fn is_waiting_for_client(&self, id: &RequestId) -> bool {
        self.entries.get(id).is_some_and(|entry| entry.waits_for_client)
    }

    fn remove_thread(&mut self, thread_id: ThreadId) -> Vec<PendingCallbackEntry> {
        self.requests_by_thread.remove(&thread_id).into_iter().flatten()
            .filter_map(|id| self.remove(&id)).collect()
    }

    /// Returns whether the entry exists and no published recipient remains.
    fn retain_published_recipients(&mut self, id: &RequestId) -> bool {
        let Some(entry) = self.entries.get_mut(id) else { return false };
        entry.connection_ids.retain(|connection_id| {
            let delivered = entry.delivered_connection_ids.contains(connection_id);
            if !delivered {
                remove_index_value(&mut self.requests_by_connection, connection_id, id);
            }
            delivered
        });
        entry.connection_ids.is_empty()
    }

    fn record_replay(&mut self, id: &RequestId, connection_id: ConnectionId) {
        if let Some(entry) = self.entries.get_mut(id) {
            if entry.connection_ids.insert(connection_id) {
                self.requests_by_connection.entry(connection_id).or_default().insert(id.clone());
            }
            entry.delivered_connection_ids.insert(connection_id);
            entry.waits_for_client = false;
        }
    }
}

#[derive(Clone, Copy)]
enum RequestResolution {
    Caller,
    Direct(ThreadId),
}

struct PendingCallbackEntry {
    resolution: RequestResolution,
    // Every terminal removal drops this guard, including cancellation cleanup.
    _settlement: tokio_util::sync::DropGuard,
    settlement: CancellationToken,
    callback: oneshot::Sender<ClientRequestResult>,
    thread_id: Option<ThreadId>,
    request: Arc<ServerRequest>,
    /// Selected recipients plus replay targets, used for publication and retirement.
    connection_ids: HashSet<ConnectionId>,
    /// Successful initial or replay publication; only these peers may settle the callback.
    delivered_connection_ids: HashSet<ConnectionId>,
    // On split lanes the resolution must follow the latest replay to this route.
    publication_fences: HashMap<ConnectionId, Arc<StdMutex<Option<super::RoutePublicationFence>>>>,
    /// No client shows the request at the moment, and the next one to open the thread will.
    waits_for_client: bool,
}

impl PendingCallbackEntry {
    fn can_wait_for_client(&self) -> bool {
        request_can_wait_for_client(&self.request, self.resolution)
    }
}

/// A decision of the user within a running turn. A dynamic tool may already have had effects, and a
/// form during startup blocks the very `thread/resume` that would show it again.
fn request_can_wait_for_client(request: &ServerRequest, resolution: RequestResolution) -> bool {
    matches!(resolution, RequestResolution::Caller)
        && matches!(
            request,
            ServerRequest::CommandExecutionRequestApproval { .. }
                | ServerRequest::FileChangeRequestApproval { .. }
                | ServerRequest::ToolRequestUserInput { .. }
                | ServerRequest::McpServerElicitationRequest { .. }
        )
}

pub(super) struct PendingCallbackRegistration {
    callbacks: Arc<StdMutex<PendingCallbackRegistry>>,
    request_id: RequestId,
}

impl Drop for PendingCallbackRegistration {
    fn drop(&mut self) {
        let removed = {
            self.callbacks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&self.request_id)
        };
        // Drop the sender after releasing the registry mutex; cancellation must
        // not depend on another async task or the originating runtime surviving.
        drop(removed);
    }
}

enum TakeCallbackResult {
    Taken(RequestId, Box<PendingCallbackEntry>),
    Unauthorized,
    Missing,
}

impl ThreadScopedOutgoingMessageSender {
    /// Claim an unanswered request without racing an admitted client reply.
    pub fn cancel_request_sync(&self, id: &RequestId) -> bool {
        self.outgoing.cancel_request_sync(id)
    }

    pub async fn abort_pending_server_requests(&self) {
        self.outgoing
            .cancel_requests_for_thread(
                self.thread_id,
                Some(turn_transition_error()),
            )
            .await
    }
}

fn callback_not_notified(request_id: &impl std::fmt::Debug, err: &impl std::fmt::Debug) -> String {
    format!("could not notify callback for {request_id:?} due to: {err:?}")
}

fn callback_receiver_closed(id: &impl std::fmt::Debug) -> String {
    format!("could not notify callback for {id:?}: receiver closed")
}

fn callback_missing(id: &impl std::fmt::Debug) -> String {
    format!("could not find callback for {id:?}")
}

impl OutgoingMessageSender {
    /// `opened_threads` are the threads that this client had asked for. A question to the user of
    /// one of them waits for the client to open the thread again: it is neither answered nor denied.
    pub async fn retire_connection_callbacks(
        &self,
        connection_id: ConnectionId,
        opened_threads: HashSet<ThreadId>,
    ) {
        let orphaned_entries = {
            // Registration and replay use the same active -> callbacks lock order.
            // Removing the connection while holding the active lock prevents a
            // later registration from authorizing only this closed connection.
            let mut active_connections = Arc::clone(&self.active_connections).lock_owned().await;
            if let Some(connection) = active_connections.remove(&connection_id) {
                connection.delivery_failure.cancel();
            }
            self.dynamic_tool_owners
                .lock()
                .await
                .remove_connection(connection_id);
            let mut callbacks = self
                .request_id_to_callback
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !self.request_publication_stopped.is_cancelled() {
                callbacks.awaited_threads.extend(opened_threads);
            }
            callbacks.remove_connection(connection_id)
        };
        for entry in orphaned_entries {
            let request_id = entry.request.id().clone();
            self.analytics_events_client
                .track_server_request_aborted(now_unix_timestamp_ms(), request_id.clone());
            if let Err(err) = entry.callback.send(Err(internal_error(
                ALL_AUTHORIZED_CONNECTIONS_DISCONNECTED_ERROR,
            ))) {
                warn!(target: "codex_app_server_rpc::outgoing_message", "{}", callback_not_notified(&request_id, &err));
            }
        }
    }

    pub async fn notify_client_response(
        &self,
        connection_id: ConnectionId,
        id: RequestId,
        result: Result,
    ) {
        let entry = self
            .take_request_callback_from_connection(connection_id, &id)
            .await;

        match entry {
            TakeCallbackResult::Taken(id, entry) => {
                if codex_protocol::timing::observations::enabled() {
                    let _ = codex_protocol::timing::observations::record("approval_response_received",
                        &entry.thread_id.map(|id| id.to_string()).unwrap_or_default(), "", &id.to_string(),
                        serde_json::json!({"connection_id":connection_id.0,
                            "scope":"server_request_response_not_runtime_resume",
                            "method":entry.request.method()}));
                }
                let completed_at_ms = now_unix_timestamp_ms();
                self.analytics_events_client.track_server_response(
                    completed_at_ms,
                    &entry.request,
                    &result,
                );
                if entry.callback.send(Ok(result)).is_err() {
                    warn!(target: "codex_app_server_rpc::outgoing_message", "{}", callback_receiver_closed(&id));
                }
            }
            TakeCallbackResult::Unauthorized => {
                warn!(target: "codex_app_server_rpc::outgoing_message",
                    "ignoring response for {id:?} from unauthorized connection {connection_id:?}"
                );
            }
            TakeCallbackResult::Missing => {
                warn!(target: "codex_app_server_rpc::outgoing_message", "{}", callback_missing(&id));
            }
        }
    }

    pub async fn notify_client_error(
        &self,
        connection_id: ConnectionId,
        id: RequestId,
        error: JSONRPCErrorError,
    ) {
        let entry = self
            .take_request_callback_from_connection(connection_id, &id)
            .await;

        match entry {
            TakeCallbackResult::Taken(id, entry) => {
                warn!(target: "codex_app_server_rpc::outgoing_message", "client responded with error for {id:?}: {error:?}");
                self.analytics_events_client
                    .track_server_request_aborted(now_unix_timestamp_ms(), id.clone());
                if entry.callback.send(Err(error)).is_err() {
                    warn!(target: "codex_app_server_rpc::outgoing_message", "{}", callback_receiver_closed(&id));
                }
            }
            TakeCallbackResult::Unauthorized => {
                warn!(target: "codex_app_server_rpc::outgoing_message", "ignoring error for {id:?} from unauthorized connection {connection_id:?}");
            }
            TakeCallbackResult::Missing => {
                warn!(target: "codex_app_server_rpc::outgoing_message", "{}", callback_missing(&id));
            }
        }
    }

    pub fn cancel_request_sync(&self, id: &RequestId) -> bool {
        let entry = self.remove_request_callback_sync(id);
        if let Some((request_id, _entry)) = entry {
            self.analytics_events_client
                .track_server_request_aborted(now_unix_timestamp_ms(), request_id);
            true
        } else {
            false
        }
    }

    pub async fn cancel_all_requests(&self, error: Option<JSONRPCErrorError>) {
        let observation = codex_protocol::timing::observations::Span::start(
            "cancel_pending_requests", "", "", "all", serde_json::Value::Null);
        let entries = {
            let mut request_id_to_callback = self
                .request_id_to_callback
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *request_id_to_callback).entries
        };

        let cancelled = entries.len();
        for entry in entries.into_values() {
            self.analytics_events_client
                .track_server_request_aborted(now_unix_timestamp_ms(), entry.request.id().clone());
            if let Some(error) = error.as_ref()
                && let Err(err) = entry.callback.send(Err(error.clone()))
            {
                let request_id = entry.request.id();
                warn!(target: "codex_app_server_rpc::outgoing_message", "{}", callback_not_notified(&request_id, &err));
            }
        }
        observation.finish("callbacks_removed", serde_json::json!({"count":cancelled}));
    }

    async fn take_request_callback_from_connection(
        &self,
        connection_id: ConnectionId,
        id: &RequestId,
    ) -> TakeCallbackResult {
        let mut request_id_to_callback = self
            .request_id_to_callback
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(entry) = request_id_to_callback.get(id) else {
            return TakeCallbackResult::Missing;
        };
        if !entry.delivered_connection_ids.contains(&connection_id) {
            return TakeCallbackResult::Unauthorized;
        }
        match request_id_to_callback.remove_entry(id) {
            Some((id, entry)) => TakeCallbackResult::Taken(id, Box::new(entry)),
            None => TakeCallbackResult::Missing,
        }
    }

    fn remove_request_callback_sync(
        &self,
        id: &RequestId,
    ) -> Option<(RequestId, PendingCallbackEntry)> {
        self.request_id_to_callback
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove_entry(id)
    }


    pub async fn cancel_requests_for_thread(
        &self,
        thread_id: ThreadId,
        error: Option<JSONRPCErrorError>,
    ) {
        // Thread unload reaches this cleanup even when backpressure prevents publishing
        // ThreadClosed. Do not retain per-thread dedup state until connection shutdown.
        self.component_notification_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove_thread(&thread_id.to_string());
        let entries = {
            let mut request_id_to_callback = self
                .request_id_to_callback
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if error.is_none() {
                // The thread is unloaded, not between two turns.
                request_id_to_callback.awaited_threads.remove(&thread_id);
            }
            request_id_to_callback.remove_thread(thread_id)
        };

        for entry in entries {
            self.analytics_events_client
                .track_server_request_aborted(now_unix_timestamp_ms(), entry.request.id().clone());
            if let Some(error) = error.as_ref()
                && let Err(err) = entry.callback.send(Err(error.clone()))
            {
                let request_id = entry.request.id();
                warn!(target: "codex_app_server_rpc::outgoing_message", "{}", callback_not_notified(&request_id, &err),);
            }
        }
    }
}

fn now_unix_timestamp_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or_default()
}
