mod cleanup;

pub(super) use self::cleanup::ConnectionCleanupTasks;

use crate::APP_SERVER_LOG_TARGET;
use crate::AppServerTransport;
use crate::outgoing_message::ConnectionId;
use crate::outgoing_message::OutgoingEnvelope;
use crate::outgoing_message::OutgoingMessageSender;
use crate::outgoing_message::QueuedOutgoingMessage;
use crate::transport;
use crate::transport::CHANNEL_CAPACITY;
use crate::transport::ConnectionOrigin;
use crate::transport::ConnectionState;
use crate::transport::OutboundConnectionState;
use crate::transport::StdioOutboundDrain;
use crate::transport::apply_session_capabilities;
use crate::transport::route_outgoing_envelope;
use codex_app_server_handlers::MessageProcessor;
use codex_app_server_protocol_types::JSONRPCRequest;
use codex_app_server_protocol_types::RemoteControlStatusChangedNotification;
use codex_app_server_protocol_types::ServerNotification;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::info;
use tracing::warn;

pub(crate) const OPTED_OUT_NOT_UPDATED: &str = "failed to update outbound opted-out notifications";

/// Control-plane messages from the processor/transport side to the outbound router task.
///
/// `run_main` uses two loops/tasks:
/// - processor loop: handles incoming JSON-RPC and request dispatch
/// - outbound loop: performs potentially slow writes to per-connection writers
///
/// `OutboundControlEvent` keeps those loops coordinated without sharing mutable
/// connection state directly. In particular, the outbound loop needs to know
/// when a connection opens/closes so it can route messages correctly.
pub(super) enum OutboundControlEvent {
    /// Register a new writer for an opened connection.
    Opened {
        connection_id: ConnectionId,
        state: OutboundConnectionState,
    },
    /// Remove state for a closed/disconnected connection.
    Closed { connection_id: ConnectionId },
    /// Close output admission but drain already-accepted messages before retiring writers.
    DrainOutput,
}

fn apply_outbound_control(
    connections: &mut HashMap<ConnectionId, OutboundConnectionState>,
    stdio_drain: &mut Option<StdioOutboundDrain>,
    outgoing_rx: &mut mpsc::Receiver<OutgoingEnvelope>,
    event: OutboundControlEvent,
) {
    match event {
        OutboundControlEvent::Opened {
            connection_id,
            state,
        } => {
            if stdio_drain.is_none() {
                *stdio_drain = state.stdio_drain().cloned();
            }
            connections.insert(connection_id, state);
        }
        OutboundControlEvent::Closed { connection_id } => {
            connections.remove(&connection_id);
        }
        OutboundControlEvent::DrainOutput => outgoing_rx.close(),
    }
}

fn stdio_delivery_failed(error: &impl std::fmt::Display) -> String {
    format!("stdio delivery task failed: {error}")
}

pub(super) fn spawn_outbound_router(
    mut outbound_control_rx: mpsc::Receiver<OutboundControlEvent>,
    mut outgoing_rx: mpsc::Receiver<OutgoingEnvelope>,
    stdio_outbound_drain_tx: oneshot::Sender<ConnectionId>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut outbound_connections = HashMap::<ConnectionId, OutboundConnectionState>::new();
        let mut stdio_drain = None;
        let mut delivery_tasks = tokio::task::JoinSet::new();
        let mut controls_open = true;
        let mut output_open = true;
        while controls_open || output_open {
            outbound_connections.retain(|_, state| !state.is_disconnected());
            tokio::select! {
                event = outbound_control_rx.recv(), if controls_open => {
                    match event {
                        Some(event) => apply_outbound_control(&mut outbound_connections, &mut stdio_drain, &mut outgoing_rx, event),
                        None => controls_open = false,
                    }
                }
                envelope = outgoing_rx.recv(), if output_open => {
                    let Some(envelope) = envelope else {
                        output_open = false;
                        continue;
                    };
                    // Register any earlier Opened before its first payload, but
                    // bound control work so churn cannot starve existing clients.
                    for _ in 0..CHANNEL_CAPACITY {
                        match outbound_control_rx.try_recv() {
                            Ok(event) => apply_outbound_control(&mut outbound_connections, &mut stdio_drain, &mut outgoing_rx, event),
                            Err(mpsc::error::TryRecvError::Empty) => break,
                            Err(mpsc::error::TryRecvError::Disconnected) => {
                                controls_open = false;
                                break;
                            }
                        }
                    }
                    if let Some(drain) = &stdio_drain {
                        drain.observe_retired_output(&outbound_connections, &envelope);
                    }
                    route_outgoing_envelope(&mut outbound_connections, envelope, &mut delivery_tasks).await;
                }
                result = delivery_tasks.join_next(), if !delivery_tasks.is_empty() => {
                    if let Some(Err(error)) = result {
                        panic!("{}", stdio_delivery_failed(&error));
                    }
                }
            }
        }
        // Cancellation requests retirement; joining proves that the descendant
        // has actually retired and makes worker panics part of the runtime result.
        for state in outbound_connections.values_mut() {
            state.close_delivery();
        }
        while let Some(result) = delivery_tasks.join_next().await {
            if let Err(error) = result {
                panic!("{}", stdio_delivery_failed(&error));
            }
        }
        outbound_connections.clear();
        if let Some(connection_id) = stdio_drain.and_then(|drain| drain.completed_connection()) {
            let _ = stdio_outbound_drain_tx.send(connection_id);
        }
        info!(target: APP_SERVER_LOG_TARGET, "outbound router task exited (channels drained)");
    })
}

pub(super) fn prepare_connection(
    connection_id: ConnectionId,
    origin: transport::ConnectionOrigin,
    writer: mpsc::Sender<QueuedOutgoingMessage>,
    disconnect_sender: Option<CancellationToken>,
    transport_shutdown: CancellationToken,
) -> (ConnectionState, OutboundControlEvent) {
    let mut connection = ConnectionState::new(
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
        Arc::new(transport::OutboundNotificationOptOuts::default()),
    );
    connection.disconnect = disconnect_sender
        .clone()
        .unwrap_or_else(|| transport_shutdown.clone());
    let state = OutboundConnectionState::new(
        writer,
        Arc::clone(&connection.outbound_initialized),
        Arc::clone(&connection.outbound_experimental_api_enabled),
        Arc::clone(&connection.outbound_opted_out_notification_methods),
        disconnect_sender,
        transport_shutdown,
    );
    let state = if matches!(origin, ConnectionOrigin::Stdio) {
        state.with_stdio_delivery(connection_id)
    } else if matches!(origin, ConnectionOrigin::RemoteControl) {
        state.with_remote_preview()
    } else {
        state
    };
    (
        connection,
        OutboundControlEvent::Opened {
            connection_id,
            state,
        },
    )
}

#[allow(clippy::too_many_arguments)]
#[expect(
    clippy::await_holding_invalid_type,
    reason = "The initial remote-control status snapshot holds publication ownership until it is sent"
)]
pub(super) async fn process_connection_request(
    processor: &Arc<MessageProcessor>,
    outgoing: &Arc<OutgoingMessageSender>,
    connection_id: ConnectionId,
    request: JSONRPCRequest,
    transport: &AppServerTransport,
    connection: &ConnectionState,
    remote_status_rx: &tokio::sync::watch::Receiver<RemoteControlStatusChangedNotification>,
    remote_status_publication: &tokio::sync::Mutex<()>,
) {
    let was_initialized = connection.session.initialized();
    processor
        .process_request(
            connection_id,
            request,
            transport,
            Arc::clone(&connection.session),
        )
        .await;
    if !was_initialized && connection.session.initialized() {
        if !apply_session_capabilities(
            &connection.session,
            &connection.outbound_experimental_api_enabled,
            &connection.outbound_opted_out_notification_methods,
        ) {
            warn!(target: APP_SERVER_LOG_TARGET, "{OPTED_OUT_NOT_UPDATED}");
        }
        processor
            .send_initialize_notifications_to_connection(connection_id)
            .await;
        processor
            .connection_initialized(connection_id, &connection.session)
            .await;
        // Serialize the initial snapshot and readiness with changed-status sends.
        // Sample only after acquiring publication ownership: a value captured
        // before initialization can otherwise overwrite a newer broadcast.
        let _publication = remote_status_publication.lock().await;
        let remote_status = remote_status_rx.borrow().clone();
        outgoing
            .send_server_notification_to_connections(
                &[connection_id],
                ServerNotification::RemoteControlStatusChanged(remote_status),
            )
            .await;
        connection
            .outbound_initialized
            .store(true, std::sync::atomic::Ordering::Release);
        if let Some(predecessor) = connection.replaces {
            processor.connection_replaced(predecessor, connection_id);
        }
    }
}

pub(super) async fn retire_standalone_connection(
    connection_id: ConnectionId,
    connection_state: Arc<ConnectionState>,
    processor: &Arc<MessageProcessor>,
    outbound_control_tx: &mpsc::Sender<OutboundControlEvent>,
    connection_cleanup_tasks: &mut ConnectionCleanupTasks,
    cleanup_complete: Option<oneshot::Sender<()>>,
) -> bool {
    connection_state.session.rpc_gate.close().await;
    connection_state.disconnect.cancel();
    let outbound_open = !matches!(
        outbound_control_tx.try_send(OutboundControlEvent::Closed { connection_id }),
        Err(mpsc::error::TrySendError::Closed(_))
    );
    let processor = Arc::clone(processor);
    connection_cleanup_tasks.spawn(async move {
        processor
            .connection_closed(connection_id, &connection_state.session)
            .await;
        tracing::debug!(
            target: "codex_app_server::queue_origin_custody",
            ?connection_id,
            "retired queue-origin connection"
        );
        if let Some(tx) = cleanup_complete {
            let _ = tx.send(());
        }
    });
    outbound_open
}
