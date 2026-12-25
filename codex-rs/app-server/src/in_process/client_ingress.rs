//! Owns admitting what an embedded client sends.

use std::ops::ControlFlow;

use super::CONTROL_REQUEST_CAPACITY;
use super::IN_PROCESS_CONNECTION_ID;
use super::InProcessClientMessage;
use super::TRACE_TARGET;
use super::in_process_request_is_control;
use super::processor::ProcessorCommand;
use super::runtime::EmbeddedRuntime;
use super::shutdown::ShutdownAck;
use crate::error_code::internal_error;
use codex_app_server_protocol_types::OverloadReason;
use codex_app_server_protocol_types::overloaded_error;
use tokio::sync::mpsc;
use tracing::warn;

impl EmbeddedRuntime {
    /// Stops admission, then serves what was admitted before, including a shutdown request.
    pub(super) async fn finish_client_messages(&mut self) -> ShutdownAck {
        self.client_rx.close();
        loop {
            let message = self.client_rx.recv().await;
            if let ControlFlow::Break(shutdown_ack) = self.accept_client_message(message).await {
                return shutdown_ack;
            }
        }
    }

    /// Breaks when the runtime must stop.
    pub(super) async fn accept_client_message(
        &mut self,
        message: Option<InProcessClientMessage>,
    ) -> ControlFlow<ShutdownAck> {
        match message {
            // Nobody waits any more and nothing was dispatched. Dropping a
            // waiter cannot retract a request that was.
            Some(InProcessClientMessage::Request { response_tx, .. }) if response_tx.is_closed() => {}
            Some(InProcessClientMessage::Request { request, trace, response_tx }) => {
                let request = *request;
                let request_id = request.id().clone();
                let control = in_process_request_is_control(&request);
                if !self
                    .pending
                    .admit(&request_id, control, response_tx, self.channel_capacity)
                {
                    return ControlFlow::Continue(());
                }

                match self.processor_tx.try_send_with_control_reserve(
                    ProcessorCommand::Request { request: Box::new(request), trace },
                    control,
                    CONTROL_REQUEST_CAPACITY,
                ) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        if let Some(response_tx) = self.pending.settle(&request_id) {
                            let _ = response_tx.send(Err(overloaded_error(
                                OverloadReason::InProcessRequestQueue,
                                "in-process app-server request queue is full",
                            )));
                        }
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        if let Some(response_tx) = self.pending.settle(&request_id) {
                            let _ = response_tx.send(Err(internal_error(
                                "in-process app-server request processor is closed",
                            )));
                        }
                        return ControlFlow::Break(None);
                    }
                }
            }
            Some(InProcessClientMessage::Notification { notification }) => {
                match self.processor_tx.try_send_with_control_reserve(
                    ProcessorCommand::Notification(notification),
                    false,
                    CONTROL_REQUEST_CAPACITY,
                ) {
                    Ok(()) => {}
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        warn!(target: TRACE_TARGET, "dropping in-process client notification (queue full)");
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => {
                        return ControlFlow::Break(None);
                    }
                }
            }
            Some(InProcessClientMessage::ServerRequestResponse { request_id, result }) => {
                self.outgoing_message_sender
                    .notify_client_response(IN_PROCESS_CONNECTION_ID, request_id, result)
                    .await;
            }
            Some(InProcessClientMessage::ServerRequestError { request_id, error }) => {
                self.outgoing_message_sender
                    .notify_client_error(IN_PROCESS_CONNECTION_ID, request_id, error)
                    .await;
            }
            Some(InProcessClientMessage::Shutdown { done_tx }) => {
                return ControlFlow::Break(Some(done_tx));
            }
            None => {
                return ControlFlow::Break(None);
            }
        }
        ControlFlow::Continue(())
    }
}
