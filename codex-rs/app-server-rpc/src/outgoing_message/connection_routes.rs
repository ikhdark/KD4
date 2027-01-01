//! Owns whether a connection can still receive messages.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use codex_app_server_transport::ConnectionId;
use tokio_util::sync::CancellationToken;

use super::ConnectionRequestId;
use super::OutgoingMessageSender;
use super::RequestContext;

pub(super) struct ActiveConnection {
    pub(super) outstanding: Arc<tokio::sync::Semaphore>,
    pub(super) outstanding_control: Arc<tokio::sync::Semaphore>,
    pub(super) outstanding_bytes: Arc<tokio::sync::Semaphore>,
    pub(super) initialized: Arc<AtomicBool>,
    pub(super) supports_openai_form_elicitation: bool,
    /// Settled file bodies repeat whole files. Only a client in this process,
    /// such as `exec --json`, gets them; they never go over a wire.
    pub(super) file_change_effects: bool,
    /// Streamed command output would be filtered out and lost.
    suppresses_command_output: bool,
    remote_control: bool,
    accepts_raw_results: bool,
    pub(super) delivery_failure: Arc<CancellationToken>,
}

#[derive(Clone)]
pub(super) struct DeliveryRoute {
    pub(super) initialized: Arc<AtomicBool>,
    pub(super) failed: Arc<CancellationToken>,
    pub(super) remote_control: bool,
    /// The client gets the bytes of a result, and nothing on the way reads them.
    pub(super) accepts_raw_results: bool,
}

impl DeliveryRoute {
    pub(super) fn is_current(&self, connection: Option<&ActiveConnection>) -> bool {
        !self.failed.is_cancelled()
            && connection.is_some_and(|connection| {
                Arc::ptr_eq(&connection.delivery_failure, &self.failed)
            })
    }

    pub(super) fn fail(&self) {
        self.initialized.store(false, Ordering::Release);
        self.failed.cancel();
    }
}

impl ActiveConnection {
    pub(super) fn delivery_route(&self) -> DeliveryRoute {
        DeliveryRoute {
            initialized: Arc::clone(&self.initialized),
            failed: Arc::clone(&self.delivery_failure),
            remote_control: self.remote_control,
            accepts_raw_results: self.accepts_raw_results,
        }
    }
}

impl OutgoingMessageSender {
    pub async fn connection_opened_with_runtime(
        &self,
        connection_id: ConnectionId,
        origin: codex_app_server_transport::ConnectionOrigin,
        initialized: Arc<AtomicBool>,
        delivery_failure: CancellationToken,
    ) {
        let mut active = self.active_connections.lock().await;
        self.component_notification_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove_connection(connection_id);
        active.insert(
            connection_id,
            ActiveConnection {
                // The byte budget below, not this count, bounds what a burst may hold.
                outstanding: Arc::new(tokio::sync::Semaphore::new(256)),
                outstanding_control: Arc::new(tokio::sync::Semaphore::new(8)),
                // A maximum-size fs/writeFile request includes base64 expansion.
                outstanding_bytes: Arc::new(tokio::sync::Semaphore::new(16 * 1024 * 1024)),
                initialized,
                supports_openai_form_elicitation: false,
                suppresses_command_output: false,
                file_change_effects: matches!(
                    origin,
                    codex_app_server_transport::ConnectionOrigin::InProcess
                ),
                remote_control: matches!(
                    origin,
                    codex_app_server_transport::ConnectionOrigin::RemoteControl
                ),
                accepts_raw_results: matches!(
                    origin,
                    codex_app_server_transport::ConnectionOrigin::Stdio
                        | codex_app_server_transport::ConnectionOrigin::WebSocket
                ),
                delivery_failure: Arc::new(delivery_failure),
            },
        );
    }

    pub async fn set_connection_capabilities(
        &self,
        connection_id: ConnectionId,
        supports_openai_form_elicitation: bool,
        suppresses_command_output: bool,
    ) {
        if let Some(connection) = self.active_connections.lock().await.get_mut(&connection_id) {
            connection.supports_openai_form_elicitation = supports_openai_form_elicitation;
            connection.suppresses_command_output = suppresses_command_output;
        }
    }

    /// Whether the client opted out of `command/exec/outputDelta`.
    pub async fn suppresses_command_output(&self, connection_id: ConnectionId) -> bool {
        self.active_connections
            .lock()
            .await
            .get(&connection_id)
            .is_some_and(|connection| connection.suppresses_command_output)
    }

    pub async fn connection_is_remote_control(&self, connection_id: ConnectionId) -> bool {
        self.active_connections
            .lock()
            .await
            .get(&connection_id)
            .is_some_and(|connection| connection.remote_control)
    }

    pub(super) async fn delivery_route(&self, connection_id: ConnectionId) -> Option<DeliveryRoute> {
        self.active_connections
            .lock()
            .await
            .get(&connection_id)
            .filter(|route| !route.delivery_failure.is_cancelled())
            .map(ActiveConnection::delivery_route)
    }

    pub(super) async fn request_delivery_route(
        &self,
        request_id: &ConnectionRequestId,
        context: Option<&RequestContext>,
    ) -> Option<DeliveryRoute> {
        // Once a request is registered, route capture cannot introduce another
        // cancellation point between reading its claim and arming terminal delivery.
        match context.and_then(|context| context.delivery_route.as_ref()) {
            Some(route) => (!route.failed.is_cancelled()).then(|| route.clone()),
            None => self.delivery_route(request_id.connection_id).await,
        }
    }

    pub(super) async fn fail_captured_delivery(&self, connection_id: ConnectionId, route: &DeliveryRoute) {
        let active = self.active_connections.lock().await;
        if route.is_current(active.get(&connection_id)) {
            route.fail();
        }
    }

    pub async fn fail_all_connection_delivery(&self) {
        for connection in self.active_connections.lock().await.values() {
            connection.initialized.store(false, Ordering::Release);
            connection.delivery_failure.cancel();
        }
    }

    pub async fn fail_connection_delivery(&self, connection_id: ConnectionId) {
        if let Some(connection) = self.active_connections.lock().await.get(&connection_id) {
            connection.initialized.store(false, Ordering::Release);
            connection.delivery_failure.cancel();
        }
    }
}
