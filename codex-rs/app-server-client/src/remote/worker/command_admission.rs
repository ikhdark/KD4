//! Owns admitting a client command to the remote writer.

use std::io::Error as IoError;
use std::io::ErrorKind;

use codex_app_server_protocol_types::JSONRPCError;
use codex_app_server_protocol_types::JSONRPCMessage;
use codex_app_server_protocol_types::JSONRPCResponse;
use codex_app_server_protocol_types::OverloadReason;
use codex_app_server_protocol_types::overloaded_error;
use tokio::sync::oneshot;

use super::RemotePeer;
use super::WorkerExit;
use super::pending_requests::PendingRemoteRequests;
use super::writer::RemoteWriteMessage;
use super::writer::queue_remote_frame;
use super::writer::queue_remote_write;
use crate::command::ClientAction;
use crate::remote::RemoteClientCommand;
use crate::remote::envelopes::jsonrpc_notification_from_client_notification;

#[derive(Default)]
pub(super) struct CommandAdmission {
    /// Held until the writer has room, then admitted again from the start.
    pub(super) staged_command: Option<RemoteClientCommand>,
    pub(super) closing: bool,
    pub(super) shutdown_completed_tx: Option<oneshot::Sender<()>>,
}

impl CommandAdmission {
    /// No command means that every sender is gone, which closes the connection.
    pub(super) fn admit(
        &mut self,
        command: Option<RemoteClientCommand>,
        channel_capacity: usize,
        peer: &RemotePeer,
        pending_requests: &mut PendingRemoteRequests,
    ) -> Result<(), WorkerExit> {
        let RemotePeer { endpoint, writer_tx } = peer;
        let Some(command) = command else {
            self.closing = true;
            if let Err(error) = queue_remote_write(writer_tx, None, None) {
                return Err((error.kind(), error.to_string()));
            }
            return Ok(());
        };
        if command.is_abandoned_request() {
            return Ok(());
        }
        // Reject duplicates and overload even when the writer is congested.
        // Staged commands pass through the same checks on resumption.
        let writer_full = writer_tx.capacity() == 0;
        match command {
            RemoteClientCommand::Request { request, response_tx } => {
                if pending_requests.contains_key(&request.id) {
                    let _ = response_tx.send(Err(IoError::new(
                        ErrorKind::InvalidInput,
                        format!("duplicate remote app-server request id `{}`", request.id),
                    )));
                    return Ok(());
                }
                let control = codex_app_server_protocol_types::client_request_is_control(&request.method);
                if pending_requests.at_capacity(control, channel_capacity) {
                    let _ = response_tx.send(Ok(Err(overloaded_error(
                        OverloadReason::InFlightTaskCapacity,
                        "remote app-server in-flight request capacity reached",
                    ))));
                    return Ok(());
                }
                if writer_full {
                    self.staged_command = Some(RemoteClientCommand::Request { request, response_tx });
                    return Ok(());
                }
                let request_id = request.id.clone();
                pending_requests.insert(request_id.clone(), response_tx, control);
                if let Err(err) = queue_remote_write(
                    writer_tx,
                    Some(JSONRPCMessage::Request(*request)),
                    None,
                )
                {
                    let err_message = err.to_string();
                    let message = format!(
                        "remote app server at `{endpoint}` write failed: {err_message}"
                    );
                    if let Some(response_tx) = pending_requests.remove(&request_id) {
                        let _ = response_tx.send(Err(err));
                    }
                    return Err((ErrorKind::BrokenPipe, message));
                }
            }
            command if writer_full => self.staged_command = Some(command),
            RemoteClientCommand::Action { action, response_tx } => {
                let message = match action {
                    ClientAction::Notify(notification) => JSONRPCMessage::Notification(
                        jsonrpc_notification_from_client_notification(notification),
                    ),
                    ClientAction::Resolve { request_id, result } => {
                        JSONRPCMessage::Response(JSONRPCResponse { id: request_id, result })
                    }
                    ClientAction::Reject { request_id, error } => {
                        JSONRPCMessage::Error(JSONRPCError { id: request_id, error })
                    }
                };
                if let Err(err) = queue_remote_write(writer_tx, Some(message), Some(response_tx)) {
                    return Err((err.kind(), err.to_string()));
                }
            }
            RemoteClientCommand::Shutdown { response_tx } => {
                self.closing = true;
                self.shutdown_completed_tx = Some(response_tx);
                if let Err(error) = queue_remote_frame(writer_tx, RemoteWriteMessage::ShutdownClose, None) {
                    return Err((error.kind(), error.to_string()));
                }
            }
        }
        Ok(())
    }
}
