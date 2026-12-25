use super::PendingCallbackEntry;
use super::PendingCallbackRegistration;
use super::RequestResolution;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::McpServerElicitationRequest;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ServerRequest;
use codex_app_server_protocol_types::ServerRequestResolvedNotification;
use codex_app_server_protocol_types::ServerRequestPayload;
use codex_app_server_protocol_types::ToolRequestUserInputParams;
use codex_protocol::ThreadId;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::error_code::internal_error;
use crate::outgoing_message::ActiveConnection;
use crate::outgoing_message::ClientRequestResult;
use crate::outgoing_message::ConnectionId;
use crate::outgoing_message::DeliveryRoute;
use crate::outgoing_message::OutgoingEnvelope;
use crate::outgoing_message::OutgoingMessage;
use crate::outgoing_message::OutgoingMessageSender;
use crate::outgoing_message::PendingClientRequest;
use crate::outgoing_message::RESOURCE_DELIVERY_TIMEOUT;
use crate::outgoing_message::ThreadScopedOutgoingMessageSender;
use crate::server_request_error::ALL_AUTHORIZED_CONNECTION_SENDS_FAILED_ERROR;
use crate::server_request_error::NO_ACTIVE_AUTHORIZED_CONNECTIONS_ERROR;
use crate::server_request_error::NO_INITIALIZED_CONNECTIONS_ERROR;

const DELIVERY_CANCELLED_BY_SHUTDOWN: &str = "request delivery was cancelled by shutdown";
const DELIVERY_BUDGET_EXCEEDED: &str = "request delivery exceeded the resource delivery budget";

impl ActiveConnection {
    fn accepts_request(&self, request: &ServerRequest) -> bool {
        if !self.initialized.load(Ordering::Acquire) {
            return false;
        }
        match request {
            ServerRequest::McpServerElicitationRequest { params, .. }
                if matches!(&params.request, McpServerElicitationRequest::OpenAiForm { .. }) =>
            {
                self.supports_openai_form_elicitation
            }
            _ => true,
        }
    }
}

impl PendingClientRequest {
    fn unregistered(receiver: oneshot::Receiver<ClientRequestResult>) -> Self {
        Self {
            _registration: None,
            receiver,
        }
    }
}

impl ThreadScopedOutgoingMessageSender {
    /// Failed admission has no callback ID, but still completes the response path.
    pub async fn send_request(
        &self,
        payload: ServerRequestPayload,
    ) -> (Option<RequestId>, PendingClientRequest) {
        self.send_thread_request(payload, None).await
    }

    /// Keep this thread-scoped picker eligible for replay until the caller's
    /// deadline, while granting no reply authority to the disconnected client.
    pub async fn send_artifact_picker(
        &self,
        params: ToolRequestUserInputParams,
        deadline: tokio::time::Instant,
    ) -> (Option<RequestId>, PendingClientRequest) {
        self.send_thread_request(
            ServerRequestPayload::ToolRequestUserInput(params),
            Some(deadline),
        )
        .await
    }

    async fn send_thread_request(
        &self,
        payload: ServerRequestPayload,
        artifact_picker_deadline: Option<tokio::time::Instant>,
    ) -> (Option<RequestId>, PendingClientRequest) {
        let (connection_ids, resolution) = match &payload {
            ServerRequestPayload::DynamicToolCall(_) => (
                self.experimental_api_connection_ids.as_slice(),
                RequestResolution::Direct(self.thread_id),
            ),
            _ => (self.connection_ids.as_slice(), RequestResolution::Caller),
        };
        match self
            .outgoing
            .send_request_with_picker_deadline(
                Some(connection_ids),
                payload,
                Some(self.thread_id),
                artifact_picker_deadline,
                resolution,
            )
            .await
        {
            Ok((id, receiver)) => (Some(id), receiver),
            Err(error) => {
                let (sender, receiver) = oneshot::channel();
                let _ = sender.send(Err(error));
                (None, PendingClientRequest::unregistered(receiver))
            }
        }
    }
}

impl OutgoingMessageSender {
    /// Stop standalone cleanup from issuing or replaying server requests.
    /// Keep callbacks only for peers whose request publication already committed.
    pub fn stop_server_request_publication(&self) {
        let unpublished = {
            // Initial publication and replay both commit under this same fence.
            // Do not stop the output lane: retained work still owes terminal output.
            let mut callbacks = self
                .request_id_to_callback
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.request_publication_stopped.cancel();
            let ids = callbacks.entries.keys().cloned().collect::<Vec<_>>();
            let mut unpublished = Vec::new();
            for id in &ids {
                if callbacks.retain_published_recipients(id)
                    && let Some(entry) = callbacks.remove(id)
                {
                    unpublished.push(entry);
                }
            }
            unpublished
        };
        for entry in unpublished {
            let _ = entry.callback.send(Err(internal_error(
                ALL_AUTHORIZED_CONNECTION_SENDS_FAILED_ERROR,
            )));
        }
    }

    fn next_request_id(&self) -> std::result::Result<RequestId, JSONRPCErrorError> {
        self.next_server_request_id
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map(RequestId::from)
            .map_err(|_| internal_error("app-server request IDs are exhausted"))
    }

    /// Keep callback cleanup owned by the operation during both delivery and
    /// response waiting, including when a caller's deadline drops this future.
    pub async fn send_request_to_connections_and_wait(
        &self,
        connection_ids: Option<&[ConnectionId]>,
        request: ServerRequestPayload,
        thread_id: Option<ThreadId>,
    ) -> std::result::Result<ClientRequestResult, oneshot::error::RecvError> {
        let (_, receiver) = match self
            .send_request_to_connections(connection_ids, request, thread_id)
            .await
        {
            Ok(pending) => pending,
            Err(error) => return Ok(Err(error)),
        };
        receiver.await
    }

    pub async fn send_request_to_connections(
        &self,
        connection_ids: Option<&[ConnectionId]>,
        request: ServerRequestPayload,
        thread_id: Option<ThreadId>,
    ) -> std::result::Result<(RequestId, PendingClientRequest), JSONRPCErrorError> {
        // Startup elicitations can precede the listener. Ordinary turnless
        // elicitations still use the thread-scoped caller's resolution path.
        let resolution = match (&request, thread_id) {
            (ServerRequestPayload::McpServerElicitationRequest(_), Some(id)) => {
                RequestResolution::Direct(id)
            }
            _ => RequestResolution::Caller,
        };
        self.send_request_with_picker_deadline(connection_ids, request, thread_id, None, resolution)
            .await
    }

    async fn send_request_with_picker_deadline(
        &self,
        connection_ids: Option<&[ConnectionId]>,
        request: ServerRequestPayload,
        thread_id: Option<ThreadId>,
        artifact_picker_deadline: Option<tokio::time::Instant>,
        resolution: RequestResolution,
    ) -> std::result::Result<(RequestId, PendingClientRequest), JSONRPCErrorError> {
        if let ServerRequestPayload::ToolRequestUserInput(params) = &request {
            let mut ids = HashSet::with_capacity(params.questions.len());
            if params.questions.iter().any(|question| !ids.insert(question.id.as_str())) {
                return Err(internal_error("user input question IDs must be unique"));
            }
        }
        let id = self.next_request_id()?;
        let outgoing_message_id = id.clone();
        if self.request_publication_stopped.is_cancelled() {
            return Err(internal_error(ALL_AUTHORIZED_CONNECTION_SENDS_FAILED_ERROR));
        }
        let request = Arc::new(request.request_with_id(outgoing_message_id.clone()));
        let explicit_recipients = connection_ids.is_some();
        // Keep the active-connection snapshot locked through callback registration.
        // Explicit target sets are only a capability/subscription filter; transport
        // liveness remains authoritative here.
        let active_connections = Arc::clone(&self.active_connections).lock_owned().await;
        let dynamic_owner = match thread_id {
            Some(thread_id) => self
                .dynamic_tool_owners
                .lock()
                .await
                .owner_by_thread
                .get(&thread_id)
                .copied(),
            None => None,
        };
        let mut target_connection_ids = match connection_ids {
            Some(connection_ids) => {
                let mut seen = HashSet::new();
                connection_ids
                    .iter()
                    .copied()
                    .filter(|connection_id| {
                        seen.insert(*connection_id)
                            && active_connections
                                .get(connection_id)
                                .is_some_and(|connection| connection.accepts_request(&request))
                    })
                    .collect::<Vec<_>>()
            }
            None => active_connections
                .iter()
                .filter_map(|(connection_id, connection)| {
                    connection
                        .accepts_request(&request)
                        .then_some(*connection_id)
                })
                .collect(),
        };
        if matches!(request.as_ref(), ServerRequest::DynamicToolCall { .. }) {
            if let Some(owner) = dynamic_owner {
                target_connection_ids.retain(|id| *id == owner);
            } else if target_connection_ids.len() != 1 {
                // Legacy/resumed registrations can use a sole eligible client,
                // but subscription alone cannot choose among several executors.
                target_connection_ids.clear();
            }
        }
        let authorized_connection_ids = target_connection_ids.iter().copied().collect();
        let targets = target_connection_ids.iter().filter_map(|&id| {
            active_connections.get(&id).map(|connection| (id, connection.delivery_route()))
        }).collect::<Vec<_>>();

        let (tx_approve, rx_approve) = oneshot::channel();
        if target_connection_ids.is_empty() && artifact_picker_deadline.is_none() {
            let message = if explicit_recipients {
                NO_ACTIVE_AUTHORIZED_CONNECTIONS_ERROR
            } else {
                NO_INITIALIZED_CONNECTIONS_ERROR
            };
            let _ = tx_approve.send(Err(internal_error(message)));
            return Ok((outgoing_message_id, PendingClientRequest::unregistered(rx_approve)));
        }
        let settlement = CancellationToken::new();
        {
            let mut request_id_to_callback = self
                .request_id_to_callback
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if self.request_publication_stopped.is_cancelled() {
                return Err(internal_error(ALL_AUTHORIZED_CONNECTION_SENDS_FAILED_ERROR));
            }
            request_id_to_callback.insert(
                id,
                PendingCallbackEntry {
                    _settlement: settlement.clone().drop_guard(),
                    settlement: settlement.clone(),
                    callback: tx_approve,
                    resolution,
                    thread_id,
                    request: Arc::clone(&request),
                    artifact_picker_deadline,
                    connection_ids: authorized_connection_ids,
                    delivered_connection_ids: HashSet::new(),
                    publication_fences: Default::default(),
                },
            );
        }
        // From registration until this method returns, every await is a
        // cancellation point. Remove the callback if the send future is
        // dropped before its receiver can take ownership of that cleanup.
        let pending_registration = PendingCallbackRegistration {
            callbacks: Arc::clone(&self.request_id_to_callback),
            request_id: outgoing_message_id.clone(),
        };
        drop(active_connections);

        let mut send_error = None;
        let mut analytics_connection_id = None;
        let delivery_deadline = tokio::time::Instant::now() + RESOURCE_DELIVERY_TIMEOUT;
        for (connection_id, route) in targets {
            let permit = tokio::select! {
                biased;
                _ = settlement.cancelled() => break,
                _ = self.request_publication_stopped.cancelled() => break,
                _ = route.failed.cancelled() => continue,
                _ = self.delivery_shutdown.cancelled() => {
                    send_error = Some(DELIVERY_CANCELLED_BY_SHUTDOWN);
                    break;
                }
                result = tokio::time::timeout_at(delivery_deadline, self.sender.reserve()) => {
                    match result {
                        Ok(Ok(permit)) => permit,
                        Ok(Err(_)) => {
                            send_error = Some("request output channel is closed");
                            break;
                        }
                        Err(_) => {
                            send_error = Some(DELIVERY_BUDGET_EXCEEDED);
                            break;
                        }
                    }
                }
            };
            let mut envelope = OutgoingEnvelope::ToConnection {
                connection_id,
                message: OutgoingMessage::Request(request.as_ref().clone()),
                write_complete_tx: None,
            };
            // Cancellation and recipient disconnect can remove this authority
            // while capacity and payload preparation are pending. Publish only
            // while it remains live under the same callback fence as replay.
            let _delivery = match resolution {
                RequestResolution::Direct(_) => {
                    let accepting = self.delivery_accepting.lock().await;
                    if !*accepting {
                        break;
                    }
                    Some(accepting)
                }
                RequestResolution::Caller => None,
            };
            let active = self.active_connections.lock().await;
            if !active.get(&connection_id).is_some_and(|connection| {
                route.is_current(Some(connection)) && connection.accepts_request(&request)
            }) {
                continue;
            }
            let mut callbacks = self
                .request_id_to_callback
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if self.request_publication_stopped.is_cancelled() {
                break;
            }
            let Some(entry) = callbacks.entries.get_mut(&outgoing_message_id) else {
                break;
            };
            if !entry.connection_ids.contains(&connection_id) || entry.artifact_picker_expired() {
                continue;
            }
            if self.delivery_shutdown.is_cancelled() {
                send_error = Some(DELIVERY_CANCELLED_BY_SHUTDOWN);
                break;
            }
            if tokio::time::Instant::now() >= delivery_deadline {
                send_error = Some(DELIVERY_BUDGET_EXCEEDED);
                break;
            }
            if !entry.delivered_connection_ids.contains(&connection_id) {
                self.track_request_resolution(entry, connection_id, &route, &mut envelope);
                entry.delivered_connection_ids.insert(connection_id);
                permit.send(envelope);
                analytics_connection_id.get_or_insert(connection_id);
            }
        }
        if let Some(connection_id) = analytics_connection_id {
            self.analytics_events_client
                .track_server_request(connection_id.0, &request);
        }
        if let Some(err) = send_error {
            warn!(target: "codex_app_server_rpc::outgoing_message", "failed to send request {outgoing_message_id:?} to client: {err:?}");
        }

        // Eligibility can also disappear without a channel error. Reconcile
        // ordinary requests even when every initial target was merely skipped.
        // A picker with no current recipient can wait for replay until expiry,
        // but an actual delivery failure retains its existing terminal path.
        if artifact_picker_deadline.is_none() || send_error.is_some() {
            let mut request_id_to_callback = self
                .request_id_to_callback
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let no_remaining_recipient =
                request_id_to_callback.retain_published_recipients(&outgoing_message_id);
            let undelivered_entry = no_remaining_recipient
                .then(|| request_id_to_callback.remove(&outgoing_message_id))
                .flatten();
            drop(request_id_to_callback);
            if let Some(entry) = undelivered_entry {
                let _ = entry.callback.send(Err(internal_error(
                    ALL_AUTHORIZED_CONNECTION_SENDS_FAILED_ERROR,
                )));
            }
        }
        Ok((outgoing_message_id, PendingClientRequest {
            _registration: Some(pending_registration),
            receiver: rx_approve,
        }))
    }

    /// Observe the callback's existing settlement fence, including caller
    /// cancellation and turn transitions. Only published recipients need a
    /// resolution, and resolution never implies acceptance of a reply.
    fn track_request_resolution(
        &self,
        entry: &mut PendingCallbackEntry,
        connection_id: ConnectionId,
        route: &DeliveryRoute,
        envelope: &mut OutgoingEnvelope,
    ) {
        let RequestResolution::Direct(thread_id) = entry.resolution else {
            return;
        };
        let publication = if self.has_separate_notification_lane() {
            let (receipt, fence) = self.publication_fence(false);
            let OutgoingEnvelope::ToConnection { write_complete_tx, .. } = envelope else {
                unreachable!("server requests are addressed to individual connections");
            };
            *write_complete_tx = receipt;
            let latest = entry.publication_fences.entry(connection_id).or_default();
            *latest.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(fence);
            Some(Arc::clone(latest))
        } else {
            None
        };
        if entry.delivered_connection_ids.contains(&connection_id) {
            return;
        }
        let request_id = entry.request.id().clone();
        let settled = entry.settlement.clone();
        let route = route.clone();
        let shutdown = self.delivery_shutdown.clone();
        let active = Arc::clone(&self.active_connections);
        let sender = self.notification_sender().clone();
        self.delivery_tasks.spawn(async move {
            tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = route.failed.cancelled() => return,
                _ = settled.cancelled() => {}
            }
            let publish = async {
                if let Some(latest) = publication {
                    let fence = latest.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()?;
                    fence.wait().await.then_some(())?;
                }
                let permit = sender.reserve().await.ok()?;
                let connections = active.lock().await;
                if route.is_current(connections.get(&connection_id)) && !shutdown.is_cancelled() {
                    let notification = ServerNotification::ServerRequestResolved(
                        ServerRequestResolvedNotification {
                            thread_id: thread_id.to_string(),
                            request_id,
                        },
                    );
                    permit.send(OutgoingEnvelope::ToConnection {
                        connection_id,
                        message: OutgoingMessage::AppServerNotification(notification),
                        write_complete_tx: None,
                    });
                }
                Some(())
            };
            let result = tokio::select! {
                _ = shutdown.cancelled() => return,
                _ = route.failed.cancelled() => return,
                result = tokio::time::timeout(RESOURCE_DELIVERY_TIMEOUT, publish) => result,
            };
            if !matches!(result, Ok(Some(())))
                && !shutdown.is_cancelled()
                && route.is_current(active.lock().await.get(&connection_id))
            {
                warn!(?connection_id, "failed to enqueue server request resolution");
                route.fail();
            }
        });
    }

    /// True only when all replay-eligible requests from the snapshot were
    /// enqueued or no longer need delivery. A delivery failure retires this
    /// route; callers must not continue the resume sequence as a success.
    #[must_use]
    pub async fn replay_requests_to_connection_for_thread(
        &self,
        connection_id: ConnectionId,
        thread_id: ThreadId,
        _experimental_api_enabled: bool,
    ) -> bool {
        enum ReplayStop {
            PublicationStopped,
            RouteClosed,
            Shutdown,
            LaneClosed,
            Deadline,
        }

        if self.request_publication_stopped.is_cancelled() {
            return false;
        }
        let observation = codex_protocol::timing::observations::Span::start(
            "request_replay", &thread_id.to_string(), "", &connection_id.0.to_string(),
            serde_json::json!({"scope":"eligible_pending_requests_not_dynamic_tool_reexecution"}));
        let (requests, route) = {
            let active = self.active_connections.lock().await;
            let Some(connection) = active.get(&connection_id).filter(|connection| {
                connection.initialized.load(Ordering::Acquire)
                    && !connection.delivery_failure.is_cancelled()
            }) else {
                observation.finish("route_closed", serde_json::Value::Null);
                return false;
            };
            let callbacks = self
                .request_id_to_callback
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let requests = callbacks.requests_by_thread.get(&thread_id).into_iter().flatten()
                .filter_map(|request_id| {
                let entry = callbacks.get(request_id)?;
                if entry.artifact_picker_expired() {
                    return None;
                }
                // Execution may already have produced effects. Subscription
                // replay supplies no deduplication or result-reuse contract.
                if matches!(entry.request.as_ref(), ServerRequest::DynamicToolCall { .. })
                    || !connection.accepts_request(&entry.request)
                {
                    return None;
                }
                Some((request_id.clone(), entry.settlement.clone(), Arc::downgrade(&entry.request), entry.resolution))
            }).collect::<Vec<_>>();
            (requests, connection.delivery_route())
        };
        let delivery_deadline = tokio::time::Instant::now() + RESOURCE_DELIVERY_TIMEOUT;
        if codex_protocol::timing::observations::enabled() {
            let _ = codex_protocol::timing::observations::record("request_replay_inventory",
                &thread_id.to_string(), "", &connection_id.0.to_string(), serde_json::json!({
                    "actual_count":requests.len(), "retention_complete":requests.len() <= 8192,
                    "expected_request_ids":requests.iter().take(8192).map(|(id, ..)| id).collect::<Vec<_>>(),
                    "scope":"eligible_pending_requests_at_snapshot; settlement_can_remove_before_enqueue",
                    "budget_ms":RESOURCE_DELIVERY_TIMEOUT.as_millis()}));
        }
        let outcome = async {
            for (request_id, settlement, request, resolution) in requests {
                let permit = tokio::select! {
                    biased;
                    _ = self.request_publication_stopped.cancelled() => return Err(ReplayStop::PublicationStopped),
                    _ = route.failed.cancelled() => return Err(ReplayStop::RouteClosed),
                    _ = settlement.cancelled() => continue,
                    _ = self.delivery_shutdown.cancelled() => return Err(ReplayStop::Shutdown),
                    result = tokio::time::timeout_at(delivery_deadline, self.sender.reserve()) => {
                        match result {
                            Ok(Ok(permit)) => permit,
                            Ok(Err(_)) => return Err(ReplayStop::LaneClosed),
                            Err(_) => return Err(ReplayStop::Deadline),
                        }
                    }
                };
                // The replay inventory does not keep a settled request's payload alive.
                let Some(request) = request.upgrade() else { continue };
                let mut envelope = OutgoingEnvelope::ToConnection {
                    connection_id,
                    message: OutgoingMessage::Request(request.as_ref().clone()),
                    write_complete_tx: None,
                };
                // Revalidate route and callback authority after expensive copying
                // and keep both fenced through publication.
                let _delivery = match resolution {
                    RequestResolution::Direct(_) => {
                        let accepting = self.delivery_accepting.lock().await;
                        if !*accepting {
                            return Err(ReplayStop::Shutdown);
                        }
                        Some(accepting)
                    }
                    RequestResolution::Caller => None,
                };
                let active = self.active_connections.lock().await;
                let connection = active.get(&connection_id).filter(|connection| {
                    route.is_current(Some(connection)) && connection.initialized.load(Ordering::Acquire)
                }).ok_or(ReplayStop::RouteClosed)?;
                let mut callbacks = self
                    .request_id_to_callback
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if self.request_publication_stopped.is_cancelled() {
                    return Err(ReplayStop::PublicationStopped);
                }
                if self.delivery_shutdown.is_cancelled() {
                    return Err(ReplayStop::Shutdown);
                }
                let Some(entry) = callbacks.entries.get_mut(&request_id) else {
                    continue;
                };
                if entry.artifact_picker_expired() || !connection.accepts_request(&entry.request) {
                    continue;
                }
                if tokio::time::Instant::now() >= delivery_deadline {
                    return Err(ReplayStop::Deadline);
                }
                self.track_request_resolution(entry, connection_id, &route, &mut envelope);
                callbacks.record_replay(&request_id, connection_id);
                permit.send(envelope);
                drop(callbacks);
                drop(active);
                if codex_protocol::timing::observations::enabled() {
                    let _ = codex_protocol::timing::observations::record("request_replay_enqueued",
                        &thread_id.to_string(), "", &connection_id.0.to_string(),
                        serde_json::json!({"request_id":request_id,
                            "boundary":"queue_commit_not_peer_receipt"}));
                }
            }
            if self.request_publication_stopped.is_cancelled() {
                Err(ReplayStop::PublicationStopped)
            } else if self.delivery_shutdown.is_cancelled() {
                Err(ReplayStop::Shutdown)
            } else if route.failed.is_cancelled() {
                Err(ReplayStop::RouteClosed)
            } else {
                Ok(())
            }
        }.await;
        let result = match outcome {
            Ok(()) => "enqueued",
            Err(ReplayStop::PublicationStopped) => "publication_stopped",
            Err(ReplayStop::RouteClosed) => "route_closed",
            Err(ReplayStop::Shutdown) => "shutdown",
            Err(ReplayStop::LaneClosed | ReplayStop::Deadline) => {
                let reason = if matches!(outcome, Err(ReplayStop::LaneClosed)) {
                    "output_lane_closed"
                } else {
                    "delivery_deadline"
                };
                warn!(target: "codex_app_server_rpc::outgoing_message", ?connection_id, reason, "request replay could not complete");
                let active = self.active_connections.lock().await;
                if !self.request_publication_stopped.is_cancelled()
                    && !self.delivery_shutdown.is_cancelled()
                    && route.is_current(active.get(&connection_id))
                {
                    route.fail();
                }
                reason
            }
        };
        observation.finish(result, serde_json::Value::Null);
        outcome.is_ok()
    }
}
