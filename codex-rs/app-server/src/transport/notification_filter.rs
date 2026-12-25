//! Owns what a connection's declared capabilities hide from it.

use std::collections::HashSet;
use std::sync::RwLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use codex_app_server_protocol_types::ExperimentalApi;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ServerRequest;
use codex_app_server_rpc::connection_session::ConnectionSessionState;
use codex_app_server_transport::OutgoingMessage;
use tracing::warn;

use super::OutboundConnectionState;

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

/// Makes what a newly initialized session declared effective for its output.
/// Returns false if the opt-outs could not be updated; the caller reports that.
#[must_use]
pub(crate) fn apply_session_capabilities(
    session: &ConnectionSessionState,
    experimental_api_enabled: &AtomicBool,
    opted_out_notification_methods: &OutboundNotificationOptOuts,
) -> bool {
    let opt_outs_updated =
        opted_out_notification_methods.replace(session.opted_out_notification_methods());
    experimental_api_enabled.store(session.experimental_api_enabled(), Ordering::Release);
    opt_outs_updated
}

pub(super) fn should_skip_notification_for_connection(
    connection_state: &OutboundConnectionState,
    message: &OutgoingMessage,
) -> bool {
    should_skip_notification(
        &connection_state.experimental_api_enabled,
        &connection_state.opted_out_notification_methods,
        message,
    )
}

pub(super) fn should_skip_notification(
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
                warn!(target: super::TRANSPORT_TARGET, "failed to read outbound opted-out notifications");
                return false;
            };
            contains_method
        }
        _ => false,
    }
}

pub(super) fn filter_outgoing_message_for_connection(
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
