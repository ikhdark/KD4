//! Owns the remote-control status that a socket lifecycle may publish.

use std::sync::Arc;

use codex_app_server_protocol_types::RemoteControlConnectionStatus;
use codex_app_server_protocol_types::RemoteControlStatusChangedNotification;
use tokio::sync::watch;
use tracing::info;

use crate::transport::remote_control::enroll::RemoteControlEnrollment;
use super::super::RemoteControlLifecycle;
use super::super::publish_status_change;
use super::super::remote_control_status_with_connection_status;

#[derive(Clone)]
pub(in crate::transport::remote_control) struct RemoteControlStatusPublisher {
    tx: watch::Sender<RemoteControlStatusChangedNotification>,
    // A socket must not republish an old environment after a fast re-enable.
    pub(super) lifecycle: Option<Arc<RemoteControlLifecycle>>,
}

impl RemoteControlStatusPublisher {
    pub(in crate::transport::remote_control) fn new(tx: watch::Sender<RemoteControlStatusChangedNotification>) -> Self {
        Self { tx, lifecycle: None }
    }

    pub(super) fn retired(&self) -> bool {
        self.lifecycle.as_ref().is_some_and(|lifecycle| lifecycle.is_retired())
    }

    pub(super) fn status(&self) -> RemoteControlStatusChangedNotification {
        self.tx.borrow().clone()
    }

    pub(super) fn publish_status(&self, connection_status: RemoteControlConnectionStatus) {
        let status_change = publish_status_change(&self.tx, |status| {
            (!self.retired()).then(|| remote_control_status_with_connection_status(status, connection_status))
        });
        if let Some((previous_status, next_status)) = status_change {
            info!(
                target: super::LOG_TARGET, previous_status = ?previous_status.status,
                next_status = ?next_status.status,
                previous_environment_id = ?previous_status.environment_id,
                next_environment_id = ?next_status.environment_id,
                installation_id = %next_status.installation_id,
                server_name = %next_status.server_name,
                "remote control websocket status changed"
            );
        }
    }

    pub(super) fn publish_connected(&self, enrollment: &RemoteControlEnrollment) {
        self.tx.send_if_modified(|status| {
            if self.retired() || status.status == RemoteControlConnectionStatus::Disabled {
                return false;
            }
            status.status = RemoteControlConnectionStatus::Connected;
            status.environment_id = Some(enrollment.environment_id.clone());
            true
        });
    }

    pub(super) fn publish_connection_stopped(&self, selection_changed: bool) {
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

    pub(in crate::transport::remote_control) fn publish_environment_id(&self, environment_id: Option<String>) {
        let status_change = publish_status_change(&self.tx, |status| {
            if self.retired() || status.status == RemoteControlConnectionStatus::Disabled {
                return None;
            }
            Some(RemoteControlStatusChangedNotification {
                environment_id,
                ..status.clone()
            })
        });
        if let Some((previous_status, next_status)) = status_change {
            info!(
                target: super::LOG_TARGET, status = ?next_status.status,
                previous_environment_id = ?previous_status.environment_id,
                next_environment_id = ?next_status.environment_id,
                installation_id = %next_status.installation_id,
                server_name = %next_status.server_name,
                "remote control websocket environment changed"
            );
        }
    }
}
