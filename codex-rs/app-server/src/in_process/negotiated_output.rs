//! Owns what the embedded client has agreed to receive.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use super::TRACE_TARGET;
use crate::outgoing_message::QueuedOutgoingMessage;
use crate::transport::OutboundConnectionState;
use crate::transport::OutboundNotificationOptOuts;
use codex_app_server_rpc::connection_session::ConnectionSessionState;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::warn;

#[derive(Clone)]
pub(super) struct NegotiatedOutput {
    pub(super) initialized: Arc<AtomicBool>,
    experimental_api_enabled: Arc<AtomicBool>,
    opted_out_notification_methods: Arc<OutboundNotificationOptOuts>,
}

impl NegotiatedOutput {
    pub(super) fn new() -> Self {
        Self {
            initialized: Arc::new(AtomicBool::new(false)),
            experimental_api_enabled: Arc::new(AtomicBool::new(false)),
            opted_out_notification_methods: Arc::new(OutboundNotificationOptOuts::new(
                HashSet::new(),
            )),
        }
    }

    pub(super) fn connection_state(
        &self,
        writer_tx: mpsc::Sender<QueuedOutgoingMessage>,
        delivery_failure: &CancellationToken,
    ) -> OutboundConnectionState {
        OutboundConnectionState::new(
            writer_tx,
            Arc::clone(&self.initialized),
            Arc::clone(&self.experimental_api_enabled),
            Arc::clone(&self.opted_out_notification_methods),
            Some(delivery_failure.clone()),
            delivery_failure.clone(),
        )
        .with_in_process_delivery()
    }

    pub(super) fn adopt(&self, session: &ConnectionSessionState) {
        let opted_out_notification_methods_snapshot =
            session.opted_out_notification_methods();
        let experimental_api_enabled =
            session.experimental_api_enabled();

        if !self
            .opted_out_notification_methods
            .replace(opted_out_notification_methods_snapshot)
        {
            warn!(target: TRACE_TARGET, "failed to update outbound opted-out notifications");
        }
        self.experimental_api_enabled.store(
            experimental_api_enabled,
            Ordering::Release,
        );
    }
}
