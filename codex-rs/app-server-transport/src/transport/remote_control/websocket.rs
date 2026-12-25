//! The connection owner: state, the run loop, one connection's workers, retiring the transport generation.

mod connect;
mod decode;
mod ingress;
mod observation;
mod preference;
mod reader;
mod reconnect;
mod replay;
mod status;
mod writer;

use self::connect::ConnectOutcome;
use self::connect::ConnectorPreparation;
use self::decode::InboundDecodeOwner;
use self::replay::BoundedOutboundBuffer;
use self::writer::ServerEventReceiver;
use super::CurrentRemoteControlEnrollment;
use super::RemoteControlLifecycle;
use super::RemoteControlPairingPersistenceKey;
use super::RemoteControlPolicyDecision;
use super::desired_state::RemoteControlDesiredState;
use super::diagnostic_remote_control_url;
use super::protocol::ClientId;
use super::protocol::RemoteControlTarget;
use super::protocol::StreamId;
use super::segment::ClientSegmentReassembler;
use crate::transport::ControlReserveSender;
use crate::transport::TransportEvent;
use crate::transport::remote_control::auth::load_remote_control_auth;
use crate::transport::remote_control::client_tracker::ClientTracker;
use crate::transport::remote_control::enroll::RemoteControlEnrollment;
use codex_http_client::RouteAwareClientPool;
use codex_websocket_client::WebSocketConnection;
use codex_login::AuthManager;
use codex_login::UnauthorizedRecovery;
use codex_state::StateRuntime;
use futures::StreamExt;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tracing::info;
use tracing::warn;
pub(super) use status::RemoteControlStatusPublisher;
use observation::journal_ns;
use observation::observe_socket;
use observation::socket_failure_facts;
use observation::websocket_error_class;
use reconnect::next_reconnect_delay;

const LOG_TARGET: &str = module_path!();

pub(super) const REMOTE_CONTROL_PROTOCOL_VERSION: &str = "3";
const REMOTE_CONTROL_WEBSOCKET_PING_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(10);
const REMOTE_CONTROL_WEBSOCKET_PONG_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(60);
const REMOTE_CONTROL_CONNECTION_SHUTDOWN_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(5);

struct WebsocketState {
    outbound_buffer: BoundedOutboundBuffer,
    subscribe_cursor: Option<String>,
    next_seq_id_by_stream: HashMap<(ClientId, StreamId), u64>,
    last_ack_activity_by_stream: HashMap<(ClientId, StreamId), tokio::time::Instant>,
    client_segment_reassembler: ClientSegmentReassembler,
    inbound_decode: Arc<InboundDecodeOwner>,
    encoding_admission: [Arc<Semaphore>; 2],
}

impl WebsocketState {
    fn invalidate_client_message_stream(&mut self, client_id: &ClientId, stream_id: &StreamId) {
        self.client_segment_reassembler.invalidate_stream(client_id, stream_id);
        self.last_ack_activity_by_stream.remove(&(client_id.clone(), stream_id.clone()));
    }

}

pub(crate) struct RemoteControlWebsocket {
    remote_control_url: String,
    installation_id: String,
    server_name: String,
    remote_control_target: Option<RemoteControlTarget>,
    state_db: Option<Arc<StateRuntime>>,
    auth_manager: Arc<AuthManager>,
    status_publisher: RemoteControlStatusPublisher,
    shutdown_token: CancellationToken,
    reconnect_attempt: u64,
    auth_recovery: UnauthorizedRecovery,
    auth_change_rx: watch::Receiver<u64>,
    current_enrollment: CurrentRemoteControlEnrollment,
    transport_enrollment: Option<RemoteControlEnrollment>,
    pairing_persistence_key: RemoteControlPairingPersistenceKey,
    client_tracker: Arc<Mutex<ClientTracker>>,
    state: Arc<Mutex<WebsocketState>>,
    server_event_rx: Arc<Mutex<ServerEventReceiver>>,
    used_rx: watch::Receiver<usize>,
    desired_state_tx: Arc<watch::Sender<RemoteControlDesiredState>>,
    desired_state_rx: watch::Receiver<RemoteControlDesiredState>,
    desired_state_persistence_lock: Arc<Semaphore>,
    http_clients: RouteAwareClientPool,
    connector_preparation: ConnectorPreparation,
    policy_rx: watch::Receiver<RemoteControlPolicyDecision>,
}

pub(crate) struct RemoteControlWebsocketConfig {
    pub(crate) remote_control_url: String,
    pub(crate) installation_id: String,
    pub(crate) remote_control_target: Option<RemoteControlTarget>,
    pub(crate) server_name: String,
    pub(crate) http_clients: RouteAwareClientPool,
}

pub(super) struct RemoteControlAuthContext<'a> {
    auth_manager: &'a Arc<AuthManager>,
    auth_recovery: &'a mut UnauthorizedRecovery,
    auth_change_rx: &'a mut watch::Receiver<u64>,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum WorkerJoin {
    Drained,
    AbortRequestedThenDrained,
}

#[derive(Debug, Clone, Copy, serde::Serialize)]
enum ConnectionEndReason {
    Shutdown,
    Disabled,
    EnabledWatchClosed,
    AuthChanged,
    SelectionChanged,
    CapacityRollover,
    ConnectionWorkerStopped,
}

pub(super) struct RemoteControlChannels {
    pub(super) transport_event_tx: ControlReserveSender<TransportEvent>,
    pub(super) status_publisher: RemoteControlStatusPublisher,
    pub(super) current_enrollment: CurrentRemoteControlEnrollment,
    pub(super) pairing_persistence_key: RemoteControlPairingPersistenceKey,
    pub(super) desired_state_persistence_lock: Arc<Semaphore>,
    pub(super) policy_rx: watch::Receiver<RemoteControlPolicyDecision>,
}

#[derive(Clone, Copy)]
pub(super) struct RemoteControlConnectOptions<'a> {
    installation_id: &'a str,
    server_name: &'a str,
    subscribe_cursor: Option<(&'a RemoteControlEnrollment, &'a str)>,
    app_server_client_name: Option<&'a str>,
    desired_state_tx: &'a watch::Sender<RemoteControlDesiredState>,
    desired_state_persistence_lock: &'a Arc<Semaphore>,
    http_clients: &'a RouteAwareClientPool,
    request_state: &'a super::RemoteControlEnrollmentState,
    /// Managed-requirements decision that must admit the current identity before any backend
    /// contact for its account.
    policy: &'a watch::Receiver<RemoteControlPolicyDecision>,
}

impl RemoteControlWebsocket {
    pub(crate) fn new(
        config: RemoteControlWebsocketConfig,
        state_db: Option<Arc<StateRuntime>>,
        auth_manager: Arc<AuthManager>,
        channels: RemoteControlChannels,
        shutdown_token: CancellationToken,
        desired_state_tx: Arc<watch::Sender<RemoteControlDesiredState>>,
    ) -> Self {
        let shutdown_token = shutdown_token.child_token();
        let (server_event_tx, server_event_rx) = mpsc::channel(super::CHANNEL_CAPACITY);
        let (server_status_tx, server_status_rx) = mpsc::channel(super::STATUS_REPLAY_SLOTS);
        let (outbound_buffer, used_rx) = BoundedOutboundBuffer::new();
        let client_tracker = ClientTracker::new(
            server_event_tx,
            server_status_tx,
            channels.transport_event_tx,
            outbound_buffer.retired_tx.clone(),
            &shutdown_token,
        );
        let auth_recovery = auth_manager.unauthorized_recovery();
        let auth_change_rx = auth_manager.auth_change_receiver();

        let desired_state_rx = desired_state_tx.subscribe();
        Self {
            remote_control_url: config.remote_control_url,
            installation_id: config.installation_id,
            server_name: config.server_name,
            remote_control_target: config.remote_control_target,
            state_db,
            auth_manager,
            status_publisher: channels.status_publisher,
            shutdown_token,
            reconnect_attempt: 0,
            auth_recovery,
            auth_change_rx,
            current_enrollment: channels.current_enrollment,
            transport_enrollment: None,
            pairing_persistence_key: channels.pairing_persistence_key,
            client_tracker: Arc::new(Mutex::new(client_tracker)),
            state: Arc::new(Mutex::new(WebsocketState {
                outbound_buffer,
                subscribe_cursor: None,
                next_seq_id_by_stream: HashMap::new(),
                last_ack_activity_by_stream: HashMap::new(),
                client_segment_reassembler: ClientSegmentReassembler::default(),
                inbound_decode: Arc::default(),
                encoding_admission: std::array::from_fn(|_| Arc::new(Semaphore::new(1))),
            })),
            server_event_rx: Arc::new(Mutex::new(ServerEventReceiver {
                receiver: server_event_rx,
                status: server_status_rx,
                queued: VecDeque::new(),
                encoding: [None, None],
                capacity_recovery_requested: false,
            })),
            used_rx,
            desired_state_tx,
            desired_state_rx,
            desired_state_persistence_lock: channels.desired_state_persistence_lock,
            http_clients: config.http_clients,
            connector_preparation: ConnectorPreparation::default(),
            policy_rx: channels.policy_rx,
        }
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "remote-control client shutdown must serialize tracker state"
    )]
    pub(crate) async fn run(
        mut self,
        app_server_client_name_rx: Option<oneshot::Receiver<String>>,
    ) {
        info!(
            remote_control_url = %diagnostic_remote_control_url(&self.remote_control_url),
            installation_id = %self.installation_id,
            server_name = %self.server_name,
            initial_desired_state = ?*self.desired_state_rx.borrow(),
            "app-server remote control websocket loop started"
        );
        let app_server_client_name = match self
            .wait_for_app_server_client_name(app_server_client_name_rx)
            .await
        {
            Ok(app_server_client_name) => app_server_client_name,
            Err(_) => {
                warn!(
                    remote_control_url = %diagnostic_remote_control_url(&self.remote_control_url),
                    installation_id = %self.installation_id,
                    server_name = %self.server_name,
                    shutdown_requested = self.shutdown_token.is_cancelled(),
                    "app-server remote control websocket loop stopped before client name was ready"
                );
                self.client_tracker.lock().await.shutdown().await;
                return;
            }
        };
        self.pairing_persistence_key
            .send_replace(app_server_client_name.clone());
        // Keep replay custody bound to the lifecycle that admitted it, even
        // when a disable/enable pair coalesces to Enabled in the watch.
        let mut lifecycle = self.current_enrollment.lifecycle();
        loop {
            if !self.wait_for_startup_or_enablement().await {
                info!(
                    remote_control_url = %diagnostic_remote_control_url(&self.remote_control_url),
                    installation_id = %self.installation_id,
                    server_name = %self.server_name,
                    shutdown_requested = self.shutdown_token.is_cancelled(),
                    current_status = ?self.status_publisher.status().status,
                    "app-server remote control websocket loop exiting while waiting for enablement"
                );
                break;
            }

            if lifecycle.is_retired() {
                self.retire_transport().await;
                lifecycle = self.current_enrollment.lifecycle();
            }
            let desired_state = *self.desired_state_rx.borrow();
            if desired_state == RemoteControlDesiredState::Unknown {
                if !self.resolve_unknown_desired_state(app_server_client_name.as_deref()).await {
                    break;
                }
                continue;
            }
            if !desired_state.is_enabled() {
                continue;
            }
            self.status_publisher.lifecycle = Some(Arc::clone(&lifecycle));

            let status = self.status_publisher.status();
            info!(
                remote_control_url = %diagnostic_remote_control_url(&self.remote_control_url),
                installation_id = %self.installation_id,
                server_name = %self.server_name,
                reconnect_attempt = self.reconnect_attempt.saturating_add(1),
                current_status = ?status.status,
                environment_id = ?status.environment_id,
                "starting app-server remote control websocket connection cycle"
            );
            let shutdown_token = self.shutdown_token.child_token();
            let outcome = tokio::select! {
                biased;
                _ = lifecycle.retirement_wake.cancelled() => ConnectOutcome::Disabled,
                outcome = self.connect(&shutdown_token, app_server_client_name.as_deref()) => outcome,
            };
            let (websocket_connection, socket_generation) = match outcome {
                ConnectOutcome::Connected(websocket_connection, generation) => (*websocket_connection, generation),
                ConnectOutcome::Disabled => {
                    self.retire_transport().await;
                    continue;
                }
                ConnectOutcome::Shutdown => break,
            };

            let connection_end_reason = self
                .run_connection(websocket_connection, shutdown_token, socket_generation, Arc::clone(&lifecycle))
                .await;
            let status = self.status_publisher.status();
            info!(
                remote_control_url = %diagnostic_remote_control_url(&self.remote_control_url),
                installation_id = %self.installation_id,
                server_name = %self.server_name,
                connection_end_reason = ?connection_end_reason,
                current_status = ?status.status,
                environment_id = ?status.environment_id,
                desired_state = ?*self.desired_state_rx.borrow(),
                "app-server remote control websocket connection cycle ended"
            );
            tokio::select! {
                _ = lifecycle.retirement_wake.cancelled() => {}
                retry = self.wait_to_reconnect_after(connection_end_reason, socket_generation) => {
                    if !retry {
                        break;
                    }
                }
            }
        }

        self.retire_transport().await;
        self.client_tracker.lock().await.shutdown().await;
        info!(
            remote_control_url = %diagnostic_remote_control_url(&self.remote_control_url),
            installation_id = %self.installation_id,
            server_name = %self.server_name,
            shutdown_requested = self.shutdown_token.is_cancelled(),
            "app-server remote control websocket loop exited"
        );
    }

    async fn wait_for_app_server_client_name(
        &self,
        app_server_client_name_rx: Option<oneshot::Receiver<String>>,
    ) -> Result<Option<String>, ()> {
        match app_server_client_name_rx {
            Some(app_server_client_name_rx) => {
                tokio::select! {
                    _ = self.shutdown_token.cancelled() => Err(()),
                    app_server_client_name = app_server_client_name_rx => match app_server_client_name {
                        Ok(app_server_client_name) => Ok(Some(app_server_client_name)),
                        Err(_) => Err(()),
                    },
                }
            }
            None => Ok(None),
        }
    }

    async fn wait_for_startup_or_enablement(&mut self) -> bool {
        if !self.desired_state_rx.borrow().is_enabled() {
            self.retire_transport().await;
        }
        tokio::select! {
            _ = self.shutdown_token.cancelled() => false,
            desired_state = self.desired_state_rx.wait_for(|state| {
                *state == RemoteControlDesiredState::Unknown || state.is_enabled()
            }) => desired_state.is_ok(),
        }
    }

    async fn run_connection(
        &mut self,
        websocket_connection: WebSocketConnection,
        shutdown_token: CancellationToken,
        socket_generation: Option<uuid::Uuid>,
        lifecycle: Arc<RemoteControlLifecycle>,
    ) -> ConnectionEndReason {
        if lifecycle.is_retired() {
            self.retire_transport().await;
            return ConnectionEndReason::Disabled;
        }
        let selected = {
            let mut tracker = self.client_tracker.lock().await;
            self.transport_enrollment.as_ref().is_some_and(|enrollment| {
                self.current_enrollment.if_selected(enrollment, || {
                    tracker.activity = self.current_enrollment.client_activity();
                })
            })
        };
        if !selected {
            self.status_publisher.publish_connection_stopped(/*selection_changed*/ true);
            self.retire_transport().await;
            return ConnectionEndReason::SelectionChanged;
        }
        let connected_at = tokio::time::Instant::now();
        let (websocket_writer, websocket_reader) = websocket_connection.split();
        let mut join_set = tokio::task::JoinSet::new();

        join_set.spawn(Self::run_server_writer(
            self.state.clone(),
            self.server_event_rx.clone(),
            self.used_rx.clone(),
            websocket_writer,
            REMOTE_CONTROL_WEBSOCKET_PING_INTERVAL,
            shutdown_token.clone(),
            socket_generation,
        ));
        join_set.spawn(Self::run_websocket_reader(
            self.client_tracker.clone(),
            self.state.clone(),
            websocket_reader,
            REMOTE_CONTROL_WEBSOCKET_PONG_TIMEOUT,
            shutdown_token.clone(),
            socket_generation,
        ));

        let mut desired_state_rx = self.desired_state_rx.clone();
        let account_id = self
            .transport_enrollment
            .as_ref()
            .map(|enrollment| enrollment.account_id.clone());
        let auth_changed = async {
            loop {
                // Check before waiting too: an auth change may have arrived during the handshake.
                let observed_account = match load_remote_control_auth(&self.auth_manager).await {
                    Ok(auth) => Some(auth.account_id),
                    Err(_) => {
                        // Request credentials can be momentarily unusable during a
                        // same-account rotation. An established socket only needs the
                        // authoritative identity, not another usable token snapshot.
                        self.auth_manager.policy_auth_snapshot().ok()
                            .and_then(|(_, auth)| auth)
                            .and_then(|auth| auth.get_account_id())
                    }
                };
                if observed_account != account_id {
                    return;
                }
                if self.auth_change_rx.changed().await.is_err() {
                    return;
                }
            }
        };
        let mut selection_changed = self.current_enrollment.selection_changed.subscribe();
        let observe_selection = async {
            loop {
                let still_selected = self.transport_enrollment.as_ref().is_some_and(|enrollment| {
                    self.current_enrollment.if_selected(enrollment, || {})
                });
                if !still_selected || selection_changed.changed().await.is_err() {
                    return;
                }
            }
        };
        let mut connection_end_reason = tokio::select! {
            _ = observe_selection => {
                self.status_publisher.publish_connection_stopped(/*selection_changed*/ true);
                ConnectionEndReason::SelectionChanged
            }
            _ = auth_changed => ConnectionEndReason::AuthChanged,
            _ = shutdown_token.cancelled() => ConnectionEndReason::Shutdown,
            _ = lifecycle.retirement_wake.cancelled() => ConnectionEndReason::Disabled,
            changed = desired_state_rx.wait_for(|state| !state.is_enabled()) => {
                if changed.is_ok() {
                    ConnectionEndReason::Disabled
                } else {
                    ConnectionEndReason::EnabledWatchClosed
                }
            }
            _ = join_set.join_next() => {
                self.status_publisher.publish_connection_stopped(/*selection_changed*/ false);
                ConnectionEndReason::ConnectionWorkerStopped
            }
        };
        shutdown_token.cancel();
        // The child token may already be cancelled by the parent. This marks
        // the connection owner's cancellation boundary, not the first signal.
        let cancel_boundary_ns = socket_generation.and_then(|_| journal_ns(std::time::Instant::now()));

        let worker_join = Self::join_connection_workers(&mut join_set, REMOTE_CONTROL_CONNECTION_SHUTDOWN_TIMEOUT)
            .await;
        if matches!(connection_end_reason, ConnectionEndReason::ConnectionWorkerStopped)
            && self.server_event_rx.lock().await.capacity_recovery_requested
        {
            connection_end_reason = ConnectionEndReason::CapacityRollover;
        }
        if socket_generation.is_some() {
            observe_socket(socket_generation, "mobile_socket_ended", serde_json::json!({
                "reason": connection_end_reason,
                "socket_cancel_boundary_ns": cancel_boundary_ns,
                "connection_workers_joined_ns": journal_ns(std::time::Instant::now()),
                "connection_worker_join": worker_join,
            }));
        }
        if matches!(
            connection_end_reason,
            ConnectionEndReason::AuthChanged | ConnectionEndReason::Disabled | ConnectionEndReason::SelectionChanged
        ) {
            self.retire_transport().await;
        } else if matches!(connection_end_reason, ConnectionEndReason::CapacityRollover) {
            warn!("remote control stream identity capacity reached; rolling transport generation");
            self.retire_transport_generation(/*capacity_rollover*/ true).await;
        }
        if connected_at.elapsed() >= REMOTE_CONTROL_WEBSOCKET_PONG_TIMEOUT {
            self.reconnect_attempt = 0;
        }
        connection_end_reason
    }

    async fn retire_transport(&mut self) {
        self.retire_transport_generation(/*capacity_rollover*/ false).await;
    }

    async fn retire_transport_generation(&mut self, capacity_rollover: bool) {
        // Workers have stopped. Cancel virtual clients before draining their queued output.
        self.client_tracker.lock().await.retire_clients();
        {
            let mut queued = self.server_event_rx.lock().await;
            queued.queued.clear();
            queued.encoding = [None, None];
            queued.capacity_recovery_requested = false;
            while queued.try_recv().is_ok() {}
        }
        let decode_owner = {
            let mut state = self.state.lock().await;
            state.outbound_buffer.buffer_by_stream.clear();
            state.outbound_buffer.used_tx.send_replace(0);
            if (capacity_rollover || state.outbound_buffer.sequence_floor > 1)
                && let Some(next) = state.next_seq_id_by_stream.values().copied().max()
            {
                state.outbound_buffer.sequence_floor = state.outbound_buffer.sequence_floor.max(next);
            }
            state.next_seq_id_by_stream.clear();
            state.last_ack_activity_by_stream.clear();
            if capacity_rollover {
                // Resubscribe to the same enrollment at its committed frontier.
                // Don't let an already admitted initialize reopen a retired route.
                state.client_segment_reassembler.replay.retire_initializes();
            } else {
                state.subscribe_cursor = None;
                state.client_segment_reassembler = ClientSegmentReassembler::default();
            }
            Arc::clone(&state.inbound_decode)
        };
        decode_owner.retire().await;
        if !capacity_rollover {
            self.transport_enrollment = None;
        }
    }

    async fn join_connection_workers(
        join_set: &mut tokio::task::JoinSet<()>,
        shutdown_timeout: std::time::Duration,
    ) -> WorkerJoin {
        if tokio::time::timeout(shutdown_timeout, Self::drain_join_set(join_set))
            .await
            .is_ok()
        {
            return WorkerJoin::Drained;
        }

        warn!(
            shutdown_timeout = ?shutdown_timeout,
            remaining_workers = join_set.len(),
            "timed out waiting for remote control connection workers to stop; aborting"
        );
        join_set.abort_all();
        Self::drain_join_set(join_set).await;
        WorkerJoin::AbortRequestedThenDrained
    }

    async fn drain_join_set(join_set: &mut tokio::task::JoinSet<()>) {
        while join_set.join_next().await.is_some() {}
    }
}

/// Resolves when the managed-requirements decision changes.
async fn wait_for_policy_change(
    policy_rx: &mut watch::Receiver<RemoteControlPolicyDecision>,
) {
    if policy_rx.changed().await.is_err() {
        // The handle and its monitor own the sender for as long as this websocket runs.
        std::future::pending::<()>().await;
    }
}
