//! Owns the standalone server's connections while they are open.

use crate::AppServerTransport;
use crate::connection::ConnectionCleanupTasks;
use crate::connection::OutboundControlEvent;
use crate::connection::prepare_connection;
use crate::connection::process_connection_request;
use crate::outgoing_message::ConnectionId;
use crate::outgoing_message::OutgoingMessageSender;
use crate::outgoing_message::QueuedOutgoingMessage;
use crate::transport;
use crate::transport::CHANNEL_CAPACITY;
use crate::transport::ConnectionOrigin;
use crate::transport::ConnectionState;
use codex_app_server_handlers::MessageProcessor;
use codex_app_server_protocol_types::RemoteControlStatusChangedNotification;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub(super) struct LiveConnections {
    pub(super) connections: HashMap<ConnectionId, Arc<ConnectionState>>,
    pub(super) connection_cleanup_tasks: ConnectionCleanupTasks,
    pub(super) processor: Arc<MessageProcessor>,
    pub(super) initialize_notification_sender: Arc<OutgoingMessageSender>,
    pub(super) outbound_control_tx: mpsc::Sender<OutboundControlEvent>,
    pub(super) transport: AppServerTransport,
    pub(super) remote_control_status_rx:
        tokio::sync::watch::Receiver<RemoteControlStatusChangedNotification>,
    pub(super) remote_status_publication: Arc<tokio::sync::Mutex<()>>,
    // Initialization watchdogs share `connection_cleanup_tasks`; release them
    // when the loop exits so shutdown cleanup does not wait out their timer.
    pub(super) init_watchdog_shutdown: CancellationToken,
    pub(super) transport_shutdown_token: CancellationToken,
}

pub(super) struct OutboundRouterClosed;

impl LiveConnections {
    /// A refused connection is disconnected and is not an error.
    pub(super) async fn open(
        &mut self,
        connection_id: ConnectionId,
        origin: ConnectionOrigin,
        writer: mpsc::Sender<QueuedOutgoingMessage>,
        disconnect_sender: Option<CancellationToken>,
        replaces: Option<ConnectionId>,
    ) -> Result<(), OutboundRouterClosed> {
        // Each live connection reserves room for its eventual
        // close cleanup. Saturation rejects only new opens;
        // completion controls and retirement remain admitted.
        if self.connection_cleanup_tasks.len()
            .saturating_add(self.connections.len())
            .saturating_add(3) > 4 * CHANNEL_CAPACITY
        {
            if let Some(disconnect) = disconnect_sender {
                disconnect.cancel();
            } else {
                self.transport_shutdown_token.cancel();
            }
            return Ok(());
        }
        let (mut connection, outbound_opened) = prepare_connection(
            connection_id,
            origin,
            writer,
            disconnect_sender.clone(),
            self.transport_shutdown_token.clone(),
        );
        connection.replaces = replaces;
        if matches!(origin, ConnectionOrigin::WebSocket)
            && let Some(disconnect) = disconnect_sender.as_ref()
        {
            self.watch_initialization(disconnect, &connection);
        }
        match self.outbound_control_tx.try_send(outbound_opened) {
            Ok(()) => {},
            Err(mpsc::error::TrySendError::Full(_)) => {
                // Dropping the unopened outbound state retires only
                // this connection; never await a congested router.
                connection.disconnect.cancel();
                return Ok(());
            }
            Err(mpsc::error::TrySendError::Closed(_)) => return Err(OutboundRouterClosed),
        }
        let (ingress, requests) = transport::ConnectionRequestIngress::channel();
        connection.request_ingress = Some(ingress);
        let connection = Arc::new(connection);
        // Rejections can arrive before the request worker's first poll.
        // Register the route before the dispatcher can consume them.
        self.initialize_notification_sender.connection_opened_with_runtime(
            connection_id,
            origin,
            Arc::clone(&connection.outbound_initialized),
            connection.disconnect.clone(),
        ).await;
        self.spawn_request_worker(connection_id, &connection, requests);
        self.connections.insert(connection_id, connection);
        Ok(())
    }

    fn watch_initialization(&mut self, disconnect: &CancellationToken, connection: &ConnectionState) {
        let disconnect = disconnect.clone();
        let initialized = Arc::clone(&connection.outbound_initialized);
        let watchdog_shutdown = self.init_watchdog_shutdown.clone();
        self.connection_cleanup_tasks.spawn(async move {
            tokio::select! {
                _ = disconnect.cancelled() => {},
                _ = watchdog_shutdown.cancelled() => {},
                _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => {
                    if !initialized.load(std::sync::atomic::Ordering::Acquire) { disconnect.cancel(); }
                }
            }
        });
    }

    fn spawn_request_worker(
        &mut self,
        connection_id: ConnectionId,
        connection: &Arc<ConnectionState>,
        mut requests: mpsc::Receiver<transport::QueuedConnectionRequest>,
    ) {
        let worker_connection = Arc::clone(connection);
        let worker_processor = Arc::clone(&self.processor);
        let outgoing = Arc::clone(&self.initialize_notification_sender);
        let worker_transport = self.transport.clone();
        let status_rx = self.remote_control_status_rx.clone();
        let status_publication = Arc::clone(&self.remote_status_publication);
        let disconnect_on_exit = worker_connection.disconnect.clone().drop_guard();
        self.connection_cleanup_tasks.spawn(async move {
            // This guard also runs during unwinding or before
            // the worker's first poll if it is aborted.
            let disconnect_on_exit = disconnect_on_exit;
            let cancelled = worker_connection.session.rpc_gate.cancellation_token();
            loop {
                let next = tokio::select! {
                    biased;
                    _ = cancelled.cancelled() => break,
                    next = requests.recv() => next,
                };
                let Some(queued) = next else { break; };
                tokio::select! {
                    biased;
                    _ = cancelled.cancelled() => break,
                    _ = process_connection_request(
                        &worker_processor, &outgoing, connection_id,
                        queued.request, &worker_transport, &worker_connection,
                        &status_rx, &status_publication,
                    ) => {},
                }
                drop(queued._credit);
            }
            // Planned gate retirement must not preempt terminal
            // write receipts; failure/unwind still drops the guard.
            disconnect_on_exit.disarm();
        });
    }
}
