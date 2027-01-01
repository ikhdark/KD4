//! Owns what a connection's declared capabilities hide from it.

use std::collections::HashSet;
use std::sync::RwLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use codex_app_server_rpc::connection_session::ConnectionSessionState;
use codex_app_server_transport::OutgoingMessage;
use tracing::warn;

use super::OutboundConnectionState;

#[derive(Default)]
pub(crate) struct OutboundNotificationOptOuts {
    methods: RwLock<HashSet<String>>,
    has_any: AtomicBool,
}

impl OutboundNotificationOptOuts {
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
    opted_out_notification_methods: &OutboundNotificationOptOuts,
) -> bool {
    opted_out_notification_methods.replace(session.opted_out_notification_methods())
}

pub(super) fn should_skip_notification_for_connection(
    connection_state: &OutboundConnectionState,
    message: &OutgoingMessage,
) -> bool {
    should_skip_notification(
        &connection_state.opted_out_notification_methods,
        message,
    )
}

pub(super) fn should_skip_notification(
    opted_out_notification_methods: &OutboundNotificationOptOuts,
    message: &OutgoingMessage,
) -> bool {
    match message {
        OutgoingMessage::AppServerNotification(notification) => {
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
