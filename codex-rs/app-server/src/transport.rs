mod delivery;

use self::delivery::StdioDelivery;
use codex_app_server_rpc::connection_session::ConnectionSessionState;
use crate::outgoing_message::OutgoingEnvelope;
use crate::outgoing_message::OutgoingWriteReceipt;
use codex_app_server_protocol_types::ExperimentalApi;
use codex_app_server_protocol_types::ServerRequest;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::JSONRPCRequest;
use codex_app_server_transport::MAX_CONTROL_REQUEST_BYTES;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::warn;

// Keep delivery warnings on the router's original tracing target.
const TRANSPORT_TARGET: &str = module_path!();

pub use codex_app_server_transport::AppServerTransport;
pub(crate) use codex_app_server_transport::CHANNEL_CAPACITY;
pub(crate) use codex_app_server_transport::ConnectionId;
pub(crate) use codex_app_server_transport::ConnectionOrigin;
pub(crate) use codex_app_server_transport::OutgoingMessage;
pub(crate) use codex_app_server_transport::QueuedOutgoingMessage;
pub(crate) use codex_app_server_transport::RemoteControlPolicy;
pub(crate) use codex_app_server_transport::RemoteControlStartConfig;
pub use codex_app_server_transport::RemoteControlStartupMode;
pub(crate) use codex_app_server_transport::TransportEvent;
pub(crate) use codex_app_server_transport::acquire_app_server_startup_lock;
pub use codex_app_server_transport::app_server_control_socket_path;
pub(crate) use codex_app_server_transport::app_server_startup_lock_path;
pub use codex_app_server_transport::auth;
pub(crate) use codex_app_server_transport::prepare_control_socket_path;
pub(crate) use codex_app_server_transport::start_control_socket_acceptor;
pub(crate) use codex_app_server_transport::start_remote_control;
pub(crate) use codex_app_server_transport::start_stdio_connection;
pub(crate) use codex_app_server_transport::start_websocket_acceptor;
pub use codex_app_server_transport::take_remote_control_disabled_env;
pub(crate) use codex_app_server_transport::validate_websocket_listener;

pub(crate) struct ConnectionState {
    pub(crate) outbound_initialized: Arc<AtomicBool>,
    pub(crate) outbound_experimental_api_enabled: Arc<AtomicBool>,
    pub(crate) outbound_opted_out_notification_methods: Arc<OutboundNotificationOptOuts>,
    pub(crate) session: Arc<ConnectionSessionState>,
    pub(crate) request_ingress: Option<ConnectionRequestIngress>,
    pub(crate) disconnect: CancellationToken,
}

pub(crate) struct QueuedConnectionRequest {
    pub(crate) request: JSONRPCRequest,
    pub(crate) _credit: tokio::sync::OwnedSemaphorePermit,
}

pub(crate) struct ConnectionRequestIngress {
    sender: mpsc::Sender<QueuedConnectionRequest>,
    bytes: Arc<tokio::sync::Semaphore>,
    control_bytes: Arc<tokio::sync::Semaphore>,
}

const CONNECTION_REQUEST_CAPACITY: usize = 64;
const CONNECTION_CONTROL_CAPACITY: usize = 8;
const CONNECTION_REQUEST_BYTES: usize = 16 * 1024 * 1024;

impl ConnectionRequestIngress {
    pub(crate) fn channel() -> (Self, mpsc::Receiver<QueuedConnectionRequest>) {
        let (sender, receiver) =
            mpsc::channel(CONNECTION_REQUEST_CAPACITY + CONNECTION_CONTROL_CAPACITY);
        (Self {
            sender,
            bytes: Arc::new(tokio::sync::Semaphore::new(CONNECTION_REQUEST_BYTES)),
            control_bytes: Arc::new(tokio::sync::Semaphore::new(
                CONNECTION_CONTROL_CAPACITY * MAX_CONTROL_REQUEST_BYTES,
            )),
        }, receiver)
    }

    pub(crate) fn try_send(
        &self,
        request: JSONRPCRequest,
    ) -> Result<(), mpsc::error::TrySendError<JSONRPCRequest>> {
        // Reserve a slot before sizing a payload that may already be rejected.
        let slot = match self.sender.try_reserve() {
            Ok(slot) => slot,
            Err(mpsc::error::TrySendError::Full(())) =>
                return Err(mpsc::error::TrySendError::Full(request)),
            Err(mpsc::error::TrySendError::Closed(())) =>
                return Err(mpsc::error::TrySendError::Closed(request)),
        };
        let control_bytes = codex_app_server_protocol_types::client_request_is_control(&request.method)
            .then(|| codex_app_server_transport::serialized_request_bytes_up_to(
                &request, MAX_CONTROL_REQUEST_BYTES,
            ));
        let control = control_bytes.is_some_and(|bytes| bytes <= MAX_CONTROL_REQUEST_BYTES);
        if !control && self.sender.capacity() < CONNECTION_CONTROL_CAPACITY {
            return Err(mpsc::error::TrySendError::Full(request));
        }
        let (bytes, budget) = if control {
            (control_bytes.unwrap_or(MAX_CONTROL_REQUEST_BYTES), &self.control_bytes)
        } else {
            (codex_app_server_transport::serialized_request_bytes_up_to(
                &request, CONNECTION_REQUEST_BYTES,
            ), &self.bytes)
        };
        let limit = if control {
            MAX_CONTROL_REQUEST_BYTES
        } else {
            CONNECTION_REQUEST_BYTES
        };
        if bytes > limit {
            return Err(mpsc::error::TrySendError::Full(request));
        }
        let Ok(credit) = Arc::clone(budget).try_acquire_many_owned(bytes.max(1) as u32) else {
            return Err(mpsc::error::TrySendError::Full(request));
        };
        slot.send(QueuedConnectionRequest { request, _credit: credit });
        Ok(())
    }
}

impl ConnectionState {
    pub(crate) fn new(
        _origin: ConnectionOrigin,
        outbound_initialized: Arc<AtomicBool>,
        outbound_experimental_api_enabled: Arc<AtomicBool>,
        outbound_opted_out_notification_methods: Arc<OutboundNotificationOptOuts>,
    ) -> Self {
        Self {
            outbound_initialized,
            outbound_experimental_api_enabled,
            outbound_opted_out_notification_methods,
            session: Arc::new(ConnectionSessionState::new()),
            request_ingress: None,
            disconnect: CancellationToken::new(),
        }
    }
}

pub(crate) struct OutboundNotificationOptOuts {
    methods: RwLock<HashSet<String>>,
    has_any: AtomicBool,
}

impl OutboundNotificationOptOuts {
    pub(crate) fn new(methods: HashSet<String>) -> Self {
        let has_any = !methods.is_empty();
        Self {
            methods: RwLock::new(methods),
            has_any: AtomicBool::new(has_any),
        }
    }

    pub(crate) fn replace(&self, methods: HashSet<String>) -> bool {
        let Ok(mut current) = self.methods.write() else {
            return false;
        };
        let has_any = !methods.is_empty();
        *current = methods;
        self.has_any.store(has_any, Ordering::Release);
        true
    }

    fn has_any(&self) -> bool {
        self.has_any.load(Ordering::Acquire)
    }

    fn contains(&self, method: &str) -> Option<bool> {
        self.methods
            .read()
            .ok()
            .map(|methods| methods.contains(method))
    }
}

pub(crate) struct OutboundConnectionState {
    pub(crate) initialized: Arc<AtomicBool>,
    pub(crate) experimental_api_enabled: Arc<AtomicBool>,
    pub(crate) opted_out_notification_methods: Arc<OutboundNotificationOptOuts>,
    pub(crate) writer: mpsc::Sender<QueuedOutgoingMessage>,
    disconnect_sender: Option<CancellationToken>,
    transport_shutdown: CancellationToken,
    is_stdio: bool,
    is_in_process: bool,
    remote_preview: bool,
    stdio_delivery: Option<StdioDelivery>,
    stdio_drain: Option<StdioOutboundDrain>,
}

/// Retained by this runtime's router after the native writer route is removed.
/// A clean transport exit alone cannot see discarded staging or router output.
#[derive(Clone)]
pub(crate) struct StdioOutboundDrain {
    connection_id: ConnectionId,
    initialized: Arc<AtomicBool>,
    experimental_api_enabled: Arc<AtomicBool>,
    opted_out_notification_methods: Arc<OutboundNotificationOptOuts>,
    incomplete: Arc<AtomicBool>,
}

impl StdioOutboundDrain {
    pub(crate) fn completed_connection(&self) -> Option<ConnectionId> {
        (!self.incomplete.load(Ordering::Acquire)).then_some(self.connection_id)
    }

    fn mark_incomplete(&self) {
        self.incomplete.store(true, Ordering::Release);
    }

    pub(crate) fn observe_retired_output(
        &self,
        connections: &HashMap<ConnectionId, OutboundConnectionState>,
        envelope: &OutgoingEnvelope,
    ) {
        if connections.contains_key(&self.connection_id) {
            return;
        }
        let message = match envelope {
            OutgoingEnvelope::ToConnection { connection_id, message, .. }
                if *connection_id == self.connection_id => message,
            OutgoingEnvelope::Broadcast { message } if self.initialized.load(Ordering::Acquire) => {
                message
            }
            _ => return,
        };
        if !should_skip_notification(
            &self.experimental_api_enabled,
            &self.opted_out_notification_methods,
            message,
        ) {
            self.mark_incomplete();
        }
    }
}

impl OutboundConnectionState {
    pub(crate) fn new(
        writer: mpsc::Sender<QueuedOutgoingMessage>,
        initialized: Arc<AtomicBool>,
        experimental_api_enabled: Arc<AtomicBool>,
        opted_out_notification_methods: Arc<OutboundNotificationOptOuts>,
        disconnect_sender: Option<CancellationToken>,
        transport_shutdown: CancellationToken,
    ) -> Self {
        let is_stdio = disconnect_sender.is_none();
        Self {
            initialized,
            experimental_api_enabled,
            opted_out_notification_methods,
            writer,
            disconnect_sender,
            transport_shutdown,
            is_stdio,
            is_in_process: false,
            remote_preview: false,
            stdio_delivery: None,
            stdio_drain: None,
        }
    }

    pub(crate) fn with_stdio_delivery(mut self, connection_id: ConnectionId) -> Self {
        self.is_stdio = true;
        self.stdio_drain = Some(StdioOutboundDrain {
            connection_id,
            initialized: Arc::clone(&self.initialized),
            experimental_api_enabled: Arc::clone(&self.experimental_api_enabled),
            opted_out_notification_methods: Arc::clone(&self.opted_out_notification_methods),
            incomplete: Arc::new(AtomicBool::new(false)),
        });
        self
    }

    pub(crate) fn stdio_drain(&self) -> Option<&StdioOutboundDrain> {
        self.stdio_drain.as_ref()
    }

    fn mark_stdio_delivery_incomplete(&self) {
        if let Some(drain) = self.stdio_drain() {
            drain.mark_incomplete();
        }
    }

    fn failed_native_stdio_generation(&self) -> Option<ConnectionId> {
        // Only a native stdio generation can request replacement on the same
        // pipes. A different route must not overwrite its retirement reason.
        let drain = self.stdio_drain()?;
        drain.mark_incomplete();
        Some(drain.connection_id)
    }

    pub(crate) fn with_remote_preview(mut self) -> Self {
        self.remote_preview = true;
        self
    }

    pub(crate) fn close_delivery(&mut self) {
        self.stdio_delivery.take();
    }

    pub(crate) fn with_in_process_delivery(mut self) -> Self {
        self.is_in_process = true;
        self
    }

    pub(crate) fn is_disconnected(&self) -> bool {
        self.disconnect_sender.as_ref().is_some_and(CancellationToken::is_cancelled)
            || self.transport_shutdown.is_cancelled()
    }

    pub(crate) fn request_disconnect(&self) {
        self.disconnect_sender
            .as_ref()
            .unwrap_or(&self.transport_shutdown)
            .cancel();
    }
}

impl Drop for OutboundConnectionState {
    fn drop(&mut self) {
        // The router owns connection retirement even when it exits without
        // explicitly disconnecting the peer.
        self.request_disconnect();
    }
}

fn should_skip_notification_for_connection(
    connection_state: &OutboundConnectionState,
    message: &OutgoingMessage,
) -> bool {
    should_skip_notification(
        &connection_state.experimental_api_enabled,
        &connection_state.opted_out_notification_methods,
        message,
    )
}

fn should_skip_notification(
    experimental_api_enabled: &AtomicBool,
    opted_out_notification_methods: &OutboundNotificationOptOuts,
    message: &OutgoingMessage,
) -> bool {
    match message {
        OutgoingMessage::AppServerNotification(notification) => {
            if notification.experimental_reason().is_some()
                && !experimental_api_enabled.load(Ordering::Acquire)
            {
                return true;
            }
            // The common case is an empty set. Check its lock-free summary before taking the
            // lock or rendering the method name, which allocates for every stream delta.
            if !opted_out_notification_methods.has_any() {
                return false;
            }
            let method = notification.to_string();
            let Some(contains_method) = opted_out_notification_methods.contains(method.as_str())
            else {
                warn!("failed to read outbound opted-out notifications");
                return false;
            };
            contains_method
        }
        _ => false,
    }
}

fn disconnect_connection(
    connections: &mut HashMap<ConnectionId, OutboundConnectionState>,
    connection_id: ConnectionId,
) -> bool {
    if let Some(connection_state) = connections.remove(&connection_id) {
        connection_state.request_disconnect();
        return true;
    }
    false
}

async fn send_message_to_connection(
    connections: &mut HashMap<ConnectionId, OutboundConnectionState>,
    connection_id: ConnectionId,
    message: OutgoingMessage,
    write_complete_tx: Option<OutgoingWriteReceipt>,
    notification_prechecked: bool,
    delivery_tasks: &mut tokio::task::JoinSet<()>,
) -> bool {
    let Some(connection_state) = connections.get_mut(&connection_id) else {
        warn!("dropping message for disconnected connection: {connection_id:?}");
        return false;
    };
    if connection_state.is_disconnected() {
        if connection_state.stdio_drain().is_some()
            && (notification_prechecked
                || !should_skip_notification_for_connection(connection_state, &message))
        {
            connection_state.mark_stdio_delivery_incomplete();
        }
        return disconnect_connection(connections, connection_id);
    }
    let mut message = filter_outgoing_message_for_connection(connection_state, message);
    if !notification_prechecked && should_skip_notification_for_connection(connection_state, &message) {
        if let Some(receipt) = write_complete_tx
            && let Some(filtered) = receipt.filtered
        {
            let _ = filtered.send(());
        }
        return false;
    }

    if connection_state.remote_preview {
        codex_app_server_transport::observe_remote_response(
            "mobile_response_router_received", connection_id.0, &message,
        );
        codex_app_server_transport::preview_remote_notification(&mut message);
    }
    let writer = connection_state.writer.clone();
    let mut queued_message = QueuedOutgoingMessage::new(message);
    queued_message.write_complete_tx = write_complete_tx.map(|receipt| receipt.writer);
    if connection_state.remote_preview {
        queued_message.mark_remote_observation(connection_id.0);
    }
    if connection_state.is_in_process {
        // This is a dedicated single-connection response owner. Waiting here
        // cannot stall the independent client/reply dispatcher or other clients.
        let shutdown = connection_state.transport_shutdown.clone();
        let delivered = tokio::select! {
            biased;
            _ = shutdown.cancelled() => false,
            result = writer.send(queued_message) => result.is_ok(),
        };
        if delivered { false } else { disconnect_connection(connections, connection_id) }
    } else {
        // Stdio has an independent bounded delivery owner. Queue admission is
        // nonblocking here; encoding and byte-credit waits belong to that owner.
        let shutdown = connection_state.disconnect_sender.clone()
            .unwrap_or_else(|| connection_state.transport_shutdown.clone());
        if shutdown.is_cancelled() {
            connection_state.mark_stdio_delivery_incomplete();
            return disconnect_connection(connections, connection_id);
        }
        let drain = connection_state.stdio_drain.clone();
        let delivery = connection_state.stdio_delivery.get_or_insert_with(|| {
            StdioDelivery::start(
                connection_id,
                writer,
                &shutdown,
                drain,
                connection_state.remote_preview,
                delivery_tasks,
            )
        });
        if connection_state.remote_preview {
            codex_app_server_transport::observe_remote_response(
                "mobile_response_staging_offered", connection_id.0, &queued_message.message,
            );
        }
        let sent = delivery.try_send(connection_id, connection_state.is_stdio, connection_state.remote_preview, queued_message);
        if sent {
            return false;
        }
        // Queue saturation is a local, explicit delivery failure. Durable
        // thread state remains available to surviving/reconnecting clients.
        warn!(?connection_id, "retiring stdio connection after bounded output admission failed");
        if let Some(stdio_id) = connection_state.failed_native_stdio_generation() {
            codex_app_server_transport::note_stdio_output_retirement(stdio_id);
        }
        disconnect_connection(connections, connection_id)
    }
}

fn filter_outgoing_message_for_connection(
    connection_state: &OutboundConnectionState,
    message: OutgoingMessage,
) -> OutgoingMessage {
    let experimental_api_enabled = connection_state
        .experimental_api_enabled
        .load(Ordering::Acquire);
    match message {
        OutgoingMessage::AppServerNotification(ServerNotification::ThreadStarted(mut notification))
            if !experimental_api_enabled =>
        {
            notification.thread.extra = None;
            OutgoingMessage::AppServerNotification(ServerNotification::ThreadStarted(notification))
        }
        OutgoingMessage::Request(ServerRequest::CommandExecutionRequestApproval {
            request_id,
            mut params,
        }) => {
            if !experimental_api_enabled {
                params.strip_experimental_fields();
            }
            OutgoingMessage::Request(ServerRequest::CommandExecutionRequestApproval {
                request_id,
                params,
            })
        }
        _ => message,
    }
}

pub(crate) async fn route_outgoing_envelope(
    connections: &mut HashMap<ConnectionId, OutboundConnectionState>,
    envelope: OutgoingEnvelope,
    delivery_tasks: &mut tokio::task::JoinSet<()>,
) {
    let notification_prechecked = matches!(&envelope, OutgoingEnvelope::Broadcast { .. });
    let target_connection_ids = target_connection_ids(connections, &envelope);
    let (message, mut write_complete_tx) = match envelope {
        OutgoingEnvelope::ToConnection {
            message,
            write_complete_tx,
            ..
        } => (message, write_complete_tx),
        OutgoingEnvelope::Broadcast { message } => (message, None),
    };

    // Hand the value to the final recipient instead of cloning for it. Single-connection
    // delivery, which is the common case, then performs no deep clone at all.
    let mut message = Some(message);
    let target_count = target_connection_ids.len();
    for (index, connection_id) in target_connection_ids.into_iter().enumerate() {
        let is_last = index + 1 == target_count;
        let outgoing = if is_last {
            match message.take() {
                Some(outgoing) => outgoing,
                None => break,
            }
        } else {
            match message.as_ref() {
                Some(outgoing) => outgoing.clone(),
                None => break,
            }
        };
        let _ = send_message_to_connection(
            connections,
            connection_id,
            outgoing,
            write_complete_tx.take(),
            notification_prechecked,
            delivery_tasks,
        )
        .await;
    }
}

fn target_connection_ids(
    connections: &HashMap<ConnectionId, OutboundConnectionState>,
    envelope: &OutgoingEnvelope,
) -> Vec<ConnectionId> {
    match envelope {
        OutgoingEnvelope::ToConnection { connection_id, .. } => vec![*connection_id],
        OutgoingEnvelope::Broadcast { message } => connections
            .iter()
            .filter_map(|(connection_id, connection_state)| {
                // Snapshot notification eligibility once, before cloning the
                // payload. Later mutable opt-out/capability updates apply to
                // subsequent envelopes, not a second check of this one.
                (connection_state.initialized.load(Ordering::Acquire)
                    && !should_skip_notification_for_connection(connection_state, message))
                    .then_some(*connection_id)
            })
            .collect(),
    }
}

