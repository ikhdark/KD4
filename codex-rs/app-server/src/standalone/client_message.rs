//! Owns handing a client's message to its connection or the processor.

use super::client_output::ClientOutputRecorder;
use super::live_connections::LiveConnections;
use crate::APP_SERVER_LOG_TARGET;
use crate::transport::request_never_fits;
use crate::outgoing_message::ConnectionId;
use crate::outgoing_message::ConnectionRequestId;
use codex_app_server_protocol_types::JSONRPCMessage;
use codex_app_server_protocol_types::OverloadReason;
use codex_app_server_protocol_types::SERVER_OVERLOADED_RETRY;
use codex_app_server_protocol_types::overloaded_error;
use tokio::sync::mpsc;
use tracing::warn;

impl LiveConnections {
    pub(super) async fn route_client_message(
        &self,
        connection_id: ConnectionId,
        message: JSONRPCMessage,
        client_output: &mut ClientOutputRecorder,
    ) {
        match message {
            JSONRPCMessage::Request(request) => {
                let Some(connection) = self.connections.get(&connection_id) else {
                    warn!(target: APP_SERVER_LOG_TARGET, "dropping request from unknown connection: {connection_id:?}");
                    return;
                };
                let Some(ingress) = connection.request_ingress.as_ref() else {
                    connection.disconnect.cancel();
                    return;
                };
                match ingress.try_send(request) {
                    Ok(()) => {},
                    Err(mpsc::error::TrySendError::Full(request)) => {
                        // Reject only this unadmitted request. Reuse the
                        // bounded rejection owner, including ID collision
                        // and delivery-failure handling, without stalling
                        // the shared dispatcher or canceling other turns.
                        let error = if request_never_fits(&request) {
                            codex_app_server_handlers::request_too_large()
                        } else {
                            overloaded_error(
                                OverloadReason::TransportIngress,
                                SERVER_OVERLOADED_RETRY,
                            )
                        };
                        self.initialize_notification_sender.send_unregistered_error(
                            ConnectionRequestId {
                                connection_id,
                                request_id: request.id,
                            },
                            error,
                        ).await;
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        connection.disconnect.cancel();
                    }
                }
            }
            JSONRPCMessage::Response(response) => {
                if !self.connections.contains_key(&connection_id) {
                    warn!(target: APP_SERVER_LOG_TARGET, "dropping response from unknown connection: {connection_id:?}");
                    return;
                }
                self.processor.process_response(connection_id, response).await;
            }
            JSONRPCMessage::Notification(notification) => {
                if !self.connections.contains_key(&connection_id) {
                    warn!(target: APP_SERVER_LOG_TARGET, "dropping notification from unknown connection: {connection_id:?}");
                    return;
                }
                if notification.method == "diagnostics/clientOutput" {
                    client_output.record(connection_id, notification.params);
                } else {
                    self
                        .processor
                        .process_notification(connection_id, notification)
                        .await;
                }
            }
            JSONRPCMessage::Error(err) => {
                if !self.connections.contains_key(&connection_id) {
                    warn!(target: APP_SERVER_LOG_TARGET, "dropping error from unknown connection: {connection_id:?}");
                    return;
                }
                self.processor.process_error(connection_id, err).await;
            }
        }
    }
}
