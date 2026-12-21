mod connect;
mod decode;
mod ingress;
mod reader;
mod replay;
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
use super::desired_state::desired_state_from_persisted_enrollment;
use super::diagnostic_remote_control_url;
use super::protocol::ClientId;
use super::protocol::RemoteControlTarget;
use super::protocol::StreamId;
use super::remote_control_status_with_connection_status;
use super::segment::ClientSegmentReassembler;
use crate::transport::ControlReserveSender;
use crate::transport::TransportEvent;
use crate::transport::remote_control::auth::load_remote_control_auth;
use crate::transport::remote_control::client_tracker::ClientTracker;
use crate::transport::remote_control::enroll::RemoteControlEnrollment;
use codex_app_server_protocol_types::RemoteControlConnectionStatus;
use codex_app_server_protocol_types::RemoteControlStatusChangedNotification;
use codex_client::capped_backoff;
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
use tokio_tungstenite::tungstenite;
use tokio_util::sync::CancellationToken;
use tracing::info;
use tracing::warn;

const LOG_TARGET: &str = module_path!();

pub(super) const REMOTE_CONTROL_PROTOCOL_VERSION: &str = "3";
const REMOTE_CONTROL_WEBSOCKET_PING_INTERVAL: std::time::Duration =
    std::time::Duration::from_secs(10);
const REMOTE_CONTROL_WEBSOCKET_PONG_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(60);
const REMOTE_CONTROL_RECONNECT_BACKOFF_CAP: std::time::Duration =
    std::time::Duration::from_secs(30);
const REMOTE_CONTROL_CONNECTION_SHUTDOWN_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(5);

fn journal_ns(at: std::time::Instant) -> Option<u64> {
    u64::try_from(codex_protocol::timing::process_monotonic_ns_at(at)?).ok()
}

fn observe_socket(generation: Option<uuid::Uuid>, kind: &str, mut facts: serde_json::Value) {
    if let Some(generation) = generation {
        facts["socket_generation"] = generation.to_string().into();
        let _ = codex_protocol::timing::observations::record(kind, "", "", "", facts);
    }
}

fn websocket_error_class(error: &tungstenite::Error) -> &'static str {
    match error {
        tungstenite::Error::Io(_) => "io",
        tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed => "closed",
        tungstenite::Error::Tls(_) => "tls",
        tungstenite::Error::Capacity(_) => "capacity",
        tungstenite::Error::Protocol(_) => "protocol",
        tungstenite::Error::WriteBufferFull(_) => "write_buffer_full",
        tungstenite::Error::Utf8(_) => "utf8",
        tungstenite::Error::Http(_) => "http",
        tungstenite::Error::HttpFormat(_) => "http_format",
        _ => "other",
    }
}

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

#[derive(Debug, Clone, Copy)]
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

#[derive(Clone)]
pub(super) struct RemoteControlStatusPublisher {
    tx: watch::Sender<RemoteControlStatusChangedNotification>,
    // A socket must not republish an old environment after a fast re-enable.
    lifecycle: Option<Arc<RemoteControlLifecycle>>,
}

impl RemoteControlStatusPublisher {
    pub(super) fn new(tx: watch::Sender<RemoteControlStatusChangedNotification>) -> Self {
        Self { tx, lifecycle: None }
    }

    fn retired(&self) -> bool {
        self.lifecycle.as_ref().is_some_and(|lifecycle| lifecycle.is_retired())
    }

    fn status(&self) -> RemoteControlStatusChangedNotification {
        self.tx.borrow().clone()
    }

    fn publish_status(&self, connection_status: RemoteControlConnectionStatus) {
        let mut status_change = None;
        self.tx.send_if_modified(|status| {
            if self.retired() {
                return false;
            }
            let next_status =
                remote_control_status_with_connection_status(status, connection_status);
            if *status == next_status {
                return false;
            }

            status_change = Some((status.clone(), next_status.clone()));
            *status = next_status;
            true
        });
        if let Some((previous_status, next_status)) = status_change {
            info!(
                previous_status = ?previous_status.status,
                next_status = ?next_status.status,
                previous_environment_id = ?previous_status.environment_id,
                next_environment_id = ?next_status.environment_id,
                installation_id = %next_status.installation_id,
                server_name = %next_status.server_name,
                "remote control websocket status changed"
            );
        }
    }

    fn publish_connected(&self, enrollment: &RemoteControlEnrollment) {
        self.tx.send_if_modified(|status| {
            if self.retired() || status.status == RemoteControlConnectionStatus::Disabled {
                return false;
            }
            status.status = RemoteControlConnectionStatus::Connected;
            status.environment_id = Some(enrollment.environment_id.clone());
            true
        });
    }

    fn publish_connection_stopped(&self, selection_changed: bool) {
        // Compare and update under the watch lock so a concurrent disable or
        // policy/auth error cannot be overwritten by a late worker completion.
        self.tx.send_if_modified(|status| {
            if self.retired() || status.status != RemoteControlConnectionStatus::Connected {
                return false;
            }
            *status = remote_control_status_with_connection_status(
                status,
                RemoteControlConnectionStatus::Connecting,
            );
            if selection_changed {
                status.environment_id = None;
            }
            true
        });
    }

    pub(super) fn publish_environment_id(&self, environment_id: Option<String>) {
        let mut status_change = None;
        self.tx.send_if_modified(|status| {
            if self.retired() || status.status == RemoteControlConnectionStatus::Disabled {
                return false;
            }
            let next_status = RemoteControlStatusChangedNotification {
                status: status.status,
                server_name: status.server_name.clone(),
                installation_id: status.installation_id.clone(),
                environment_id,
            };
            if *status == next_status {
                return false;
            }

            status_change = Some((status.clone(), next_status.clone()));
            *status = next_status;
            true
        });
        if let Some((previous_status, next_status)) = status_change {
            info!(
                status = ?next_status.status,
                previous_environment_id = ?previous_status.environment_id,
                next_environment_id = ?next_status.environment_id,
                installation_id = %next_status.installation_id,
                server_name = %next_status.server_name,
                "remote control websocket environment changed"
            );
        }
    }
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

    async fn wait_to_reconnect_after(
        &mut self,
        connection_end_reason: ConnectionEndReason,
        socket_generation: Option<uuid::Uuid>,
    ) -> bool {
        let Some(reconnect_delay) = reconnect_delay_after_connection_end(
            connection_end_reason,
            &mut self.reconnect_attempt,
        ) else {
            return true;
        };
        observe_socket(
            socket_generation,
            "mobile_socket_reconnect_scheduled",
            serde_json::json!({
                "reason": format!("{connection_end_reason:?}"),
                "retry_delay_ms": u64::try_from(reconnect_delay.as_millis()).ok(),
            }),
        );
        warn!(
            remote_control_url = %diagnostic_remote_control_url(&self.remote_control_url),
            installation_id = %self.installation_id,
            server_name = %self.server_name,
            reconnect_delay = ?reconnect_delay,
            "remote control websocket connection stopped; delaying reconnect"
        );
        tokio::select! {
            _ = self.shutdown_token.cancelled() => false,
            changed = self.desired_state_rx.wait_for(|state| !state.is_enabled()) => changed.is_ok(),
            changed = self.auth_change_rx.changed() => {
                if changed.is_err() {
                    return false;
                }
                self.auth_recovery = self.auth_manager.unauthorized_recovery();
                true
            }
            () = wait_for_policy_change(&mut self.policy_rx) => true,
            _ = tokio::time::sleep(reconnect_delay) => true,
        }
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

    pub(super) async fn resolve_unknown_desired_state(
        &mut self,
        app_server_client_name: Option<&str>,
    ) -> bool {
        let remote_control_target = match super::protocol::normalize_remote_control_url(
            &self.remote_control_url,
        ) {
            Ok(remote_control_target) => remote_control_target,
            Err(err) => {
                warn!(
                    "remote control preference cannot be resolved because the URL is invalid: {err}"
                );
                self.transition_unknown_to(RemoteControlDesiredState::Disabled);
                return true;
            }
        };
        self.remote_control_target = Some(remote_control_target.clone());
        let Some(state_db) = self.state_db.clone() else {
            self.transition_unknown_to(RemoteControlDesiredState::Disabled);
            return true;
        };

        let mut retry_attempt = 0;
        loop {
            if !matches!(
                *self.desired_state_rx.borrow(),
                RemoteControlDesiredState::Unknown
            ) {
                return true;
            }
            let auth = match load_remote_control_auth(&self.auth_manager).await {
                Ok(auth) => auth,
                Err(err) => {
                    info!(
                        error = %err,
                        "waiting to resolve remote control preference until authentication is available"
                    );
                    if !self
                        .wait_for_preference_resolution_retry(&mut retry_attempt)
                        .await
                    {
                        return false;
                    }
                    continue;
                }
            };
            let mut current_enrollment = self.current_enrollment.lock().await;
            let enrollment = match state_db
                .get_remote_control_enrollment(
                    &remote_control_target.websocket_url,
                    &auth.account_id,
                    app_server_client_name,
                )
                .await
            {
                Ok(enrollment) => enrollment,
                Err(err) => {
                    warn!(
                        error = %err,
                        "failed to resolve persisted remote control preference; retrying"
                    );
                    drop(current_enrollment);
                    if !self
                        .wait_for_preference_resolution_retry(&mut retry_attempt)
                        .await
                    {
                        return false;
                    }
                    continue;
                }
            };
            let desired_state = desired_state_from_persisted_enrollment(enrollment.as_ref());
            if desired_state.is_enabled()
                && matches!(
                    *self.desired_state_rx.borrow(),
                    RemoteControlDesiredState::Unknown
                )
            {
                *current_enrollment = enrollment.map(|record| {
                    RemoteControlEnrollment::from_persisted(&remote_control_target, record)
                });
            }
            drop(current_enrollment);
            self.transition_unknown_to(desired_state);
            return true;
        }
    }

    fn transition_unknown_to(&self, desired_state: RemoteControlDesiredState) {
        self.desired_state_tx.send_if_modified(|state| {
            if !matches!(*state, RemoteControlDesiredState::Unknown) {
                return false;
            }
            *state = desired_state;
            true
        });
    }

    /// Auth published by this process retries at once. The capped backoff still
    /// notices credentials written elsewhere, as the connect loop does, without
    /// reloading auth every second for a session that never signs in.
    async fn wait_for_preference_resolution_retry(&mut self, retry_attempt: &mut u64) -> bool {
        // Keep the existing polling cadence for preference resolution.
        let retry_number = (*retry_attempt).max(1);
        let retry_delay = advance_reconnect_delay(retry_attempt, retry_number);
        tokio::select! {
            _ = self.shutdown_token.cancelled() => false,
            changed = self.desired_state_rx.changed() => changed.is_ok(),
            changed = self.auth_change_rx.changed() => {
                *retry_attempt = 0;
                changed.is_ok()
            }
            _ = tokio::time::sleep(retry_delay) => true,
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

        let abort_requested = Self::join_connection_workers(&mut join_set, REMOTE_CONTROL_CONNECTION_SHUTDOWN_TIMEOUT)
            .await;
        if matches!(connection_end_reason, ConnectionEndReason::ConnectionWorkerStopped)
            && self.server_event_rx.lock().await.capacity_recovery_requested
        {
            connection_end_reason = ConnectionEndReason::CapacityRollover;
        }
        if socket_generation.is_some() {
            observe_socket(socket_generation, "mobile_socket_ended", serde_json::json!({
                "reason": format!("{connection_end_reason:?}"),
                "socket_cancel_boundary_ns": cancel_boundary_ns,
                "connection_workers_joined_ns": journal_ns(std::time::Instant::now()),
                "connection_worker_join": if abort_requested { "abort_requested_then_drained" } else { "drained" },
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
    ) -> bool {
        if tokio::time::timeout(shutdown_timeout, Self::drain_join_set(join_set))
            .await
            .is_ok()
        {
            return false;
        }

        warn!(
            shutdown_timeout = ?shutdown_timeout,
            remaining_workers = join_set.len(),
            "timed out waiting for remote control connection workers to stop; aborting"
        );
        join_set.abort_all();
        Self::drain_join_set(join_set).await;
        true
    }

    async fn drain_join_set(join_set: &mut tokio::task::JoinSet<()>) {
        while join_set.join_next().await.is_some() {}
    }
}

fn next_reconnect_delay(reconnect_attempt: &mut u64) -> std::time::Duration {
    // The stored counter is zero-based; the backoff takes the ordinal
    // reported for this attempt, including jitter on the first retry.
    let retry_number = reconnect_attempt.saturating_add(1);
    advance_reconnect_delay(reconnect_attempt, retry_number)
}

fn advance_reconnect_delay(
    reconnect_attempt: &mut u64,
    retry_number: u64,
) -> std::time::Duration {
    let reconnect_delay = capped_backoff(
        std::time::Duration::from_millis(200),
        retry_number,
        std::time::Duration::from_secs(30),
    )
    .min(REMOTE_CONTROL_RECONNECT_BACKOFF_CAP);
    if reconnect_delay < REMOTE_CONTROL_RECONNECT_BACKOFF_CAP {
        *reconnect_attempt = (*reconnect_attempt).saturating_add(1);
    }
    reconnect_delay
}

fn reconnect_delay_after_connection_end(
    connection_end_reason: ConnectionEndReason,
    reconnect_attempt: &mut u64,
) -> Option<std::time::Duration> {
    matches!(
        connection_end_reason,
        ConnectionEndReason::ConnectionWorkerStopped
    )
    .then(|| next_reconnect_delay(reconnect_attempt))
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
