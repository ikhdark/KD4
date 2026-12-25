//! Owns telling clients that remote-control status changed.

use std::sync::Arc;

use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_transport::RemoteControlHandle;
use tokio_util::sync::CancellationToken;

use crate::connection::ConnectionCleanupTasks;
use crate::outgoing_message::OutgoingMessageSender;

pub(super) fn spawn_remote_status_publisher(
    initialize_notification_sender: &Arc<OutgoingMessageSender>,
    remote_control_handle: &RemoteControlHandle,
    connection_cleanup_tasks: &mut ConnectionCleanupTasks,
    init_watchdog_shutdown: &CancellationToken,
) -> (
    tokio::sync::watch::Receiver<
        codex_app_server_protocol_types::RemoteControlStatusChangedNotification,
    >,
    Arc<tokio::sync::Mutex<()>>,
) {
    let remote_control_status_rx = remote_control_handle.status_receiver();
    let remote_status_publication = Arc::new(tokio::sync::Mutex::new(()));
    {
        // Watch coalesces status changes while the bounded output owner is
        // congested. No status send can hold the shared ingress dispatcher.
        let mut status_rx = remote_control_status_rx.clone();
        let outgoing = Arc::clone(initialize_notification_sender);
        let stop = init_watchdog_shutdown.clone();
        let publication = Arc::clone(&remote_status_publication);
        #[expect(
            clippy::await_holding_invalid_type,
            reason = "Status changes hold publication ownership until sent so initial snapshots cannot interleave"
        )]
        connection_cleanup_tasks.spawn(async move {
            loop {
                tokio::select! {
                    _ = stop.cancelled() => break,
                    changed = status_rx.changed() => if changed.is_err() { break; },
                }
                let _publication = tokio::select! {
                    _ = stop.cancelled() => break,
                    guard = publication.lock() => guard,
                };
                let status = status_rx.borrow_and_update().clone();
                tokio::select! {
                    _ = stop.cancelled() => break,
                    _ = outgoing.send_server_notification(ServerNotification::RemoteControlStatusChanged(status)) => {},
                }
            }
        });
    }
    (remote_control_status_rx, remote_status_publication)
}
