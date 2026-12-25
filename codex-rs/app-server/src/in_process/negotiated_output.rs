//! Owns what the embedded client has agreed to receive.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use super::TRACE_TARGET;
use crate::connection::OPTED_OUT_NOT_UPDATED;
use crate::outgoing_message::QueuedOutgoingMessage;
use crate::transport::OutboundConnectionState;
use crate::transport::OutboundNotificationOptOuts;
use crate::transport::apply_session_capabilities;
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
        if !apply_session_capabilities(
            session,
            &self.experimental_api_enabled,
            &self.opted_out_notification_methods,
        ) {
            warn!(target: TRACE_TARGET, "{OPTED_OUT_NOT_UPDATED}");
        }
    }
}
