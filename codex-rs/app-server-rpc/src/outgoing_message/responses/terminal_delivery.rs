use super::ResponseEnqueueDeadlineExpired;
use super::TerminalRequestDelivery;
use std::sync::Arc;

use codex_app_server_protocol_types::ClientResponsePayload;
use codex_app_server_protocol_types::JSONRPCErrorError;
use tracing::Instrument;
use tracing::warn;

use crate::outgoing_message::ConnectionId;
use crate::outgoing_message::ConnectionRequestId;
use crate::outgoing_message::DeliveryRoute;
use crate::outgoing_message::OutgoingEnvelope;
use crate::outgoing_message::OutgoingError;
use crate::outgoing_message::OutgoingMessage;
use crate::outgoing_message::OutgoingMessageSender;
use crate::outgoing_message::OutgoingWriteReceipt;
use crate::outgoing_message::RESOURCE_DELIVERY_TIMEOUT;
use crate::outgoing_message::RoutePublicationFence;
use crate::outgoing_message::RequestContext;
use crate::outgoing_message::ThreadScopedOutgoingMessageSender;

const REQUEST_SETTLED: &str = "app-server request settled";

/// A request answered slower than this is logged with its outcome. Refusals
/// are logged at any latency: a client only shows them as a failure, and the
/// log otherwise holds nothing about a request after its receipt.
const SLOW_REQUEST: std::time::Duration = std::time::Duration::from_secs(1);

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResponseAdmission {
    Enqueued,
    Closed,
    Timeout,
    Cancelled,
}

impl ResponseAdmission {
    fn as_str(self) -> &'static str {
        match self {
            Self::Enqueued => "enqueued",
            Self::Closed => "closed",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
        }
    }
}

impl ThreadScopedOutgoingMessageSender {
    /// Bound the terminal acknowledgement even when pause persistence failed.
    pub async fn send_error_before(
        &self,
        request_id: ConnectionRequestId,
        error: JSONRPCErrorError,
        deadline: tokio::time::Instant,
    ) {
        let mut context = None;
        let mut route = None;
        let result = tokio::time::timeout_at(deadline, async {
            context = self.outgoing.request_context(&request_id);
            route = self.outgoing.request_delivery_route(&request_id, context.as_ref()).await;
            let Some(route) = route.clone() else {
                self.outgoing.finish_request_context(context.as_ref());
                return Ok(false);
            };
            self.outgoing
                .send_error_on_route(
                    context.clone(),
                    request_id.clone(),
                    error,
                    Some(deadline),
                    route,
                )
                .await
        })
        .await;
        if !matches!(result, Ok(Ok(_))) {
            if let Some(route) = &route {
                self.outgoing.fail_captured_delivery(request_id.connection_id, route).await;
            } else {
                self.outgoing.fail_connection_delivery(request_id.connection_id).await;
            }
            self.outgoing.finish_request_context(context.as_ref());
        }
    }

    pub async fn send_error(
        &self,
        request_id: ConnectionRequestId,
        error: impl Into<JSONRPCErrorError>,
    ) {
        self.outgoing.send_error(request_id, error).await;
    }
}

impl OutgoingMessageSender {
    pub async fn send_error(
        &self,
        request_id: ConnectionRequestId,
        error: impl Into<JSONRPCErrorError>,
    ) {
        self.enqueue_error(request_id, error.into(), None).await;
    }

    pub async fn send_error_with_publication_fence(
        &self,
        request_id: ConnectionRequestId,
        error: JSONRPCErrorError,
    ) -> Option<RoutePublicationFence> {
        let (receipt, fence) = self.publication_fence(false);
        self.enqueue_error(request_id, error, receipt).await.then_some(fence)
    }

    async fn enqueue_error(
        &self,
        request_id: ConnectionRequestId,
        error: JSONRPCErrorError,
        receipt: Option<OutgoingWriteReceipt>,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + RESOURCE_DELIVERY_TIMEOUT;
        let request_context = self.request_context(&request_id);
        let Some(route) = self.request_delivery_route(&request_id, request_context.as_ref()).await else {
            self.finish_request_context(request_context.as_ref());
            return false;
        };
        matches!(self.enqueue_error_on_route(
            request_context, request_id, error, Some(deadline), route, receipt,
        ).await, Ok(true))
    }

    /// Rejections retain their ID and lease without occupying shared ingress.
    /// Exhaustion fails the route instead of creating unbounded delivery tasks.
    pub async fn queue_error(
        self: &Arc<Self>,
        request_id: ConnectionRequestId,
        error: JSONRPCErrorError,
    ) {
        let context = self.request_context(&request_id);
        let Some(route) = self.request_delivery_route(&request_id, context.as_ref()).await else {
            self.finish_request_context(context.as_ref());
            return;
        };
        let delivery = TerminalRequestDelivery {
            outgoing: self,
            context: context.as_ref(),
            route: &route,
        };
        let Ok(slot) = Arc::clone(&self.rejection_slots).try_acquire_owned() else {
            self.fail_captured_delivery(request_id.connection_id, &route).await;
            delivery.finish();
            return;
        };
        {
            // Spawn under the admission lock so settlement cannot miss this task.
            let accepting = self.delivery_accepting.lock().await;
            if *accepting {
                let outgoing = Arc::clone(self);
                let context = context.clone();
                let route = route.clone();
                self.delivery_tasks.spawn(async move {
                    let _slot = slot;
                    // Keep registration until terminal admission/failure, so a second
                    // envelope cannot claim this ID while delivery is still pending.
                    tokio::select! {
                        biased;
                        _ = route.failed.cancelled() => {}
                        _ = outgoing.send_error_on_route(context.clone(), request_id, error, None, route.clone()) => {}
                    }
                    outgoing.finish_request_context(context.as_ref());
                });
                delivery.transfer();
                return;
            }
        }
        self.fail_captured_delivery(request_id.connection_id, &route).await;
        delivery.finish();
    }

    /// Claim a rejected envelope too: otherwise an oversized duplicate could
    /// publish a same-ID error while the original request still owns that ID.
    pub async fn send_unregistered_error(
        self: &Arc<Self>,
        request_id: ConnectionRequestId,
        error: JSONRPCErrorError,
    ) {
        let context = RequestContext::new(request_id.clone(), tracing::Span::none(), None);
        if self.register_request_context(context).await {
            self.queue_error(request_id, error).await;
        } else {
            self.fail_connection_delivery(request_id.connection_id)
                .await;
        }
    }

    pub async fn send_result<T, E>(
        &self,
        request_id: ConnectionRequestId,
        result: std::result::Result<T, E>,
    ) where
        T: Into<ClientResponsePayload>,
        E: Into<JSONRPCErrorError>,
    {
        match result {
            Ok(response) => {
                self.send_response(request_id, response).await;
            }
            Err(error) => self.send_error(request_id, error).await,
        }
    }

    pub(super) async fn send_error_on_route(
        &self,
        request_context: Option<RequestContext>,
        request_id: ConnectionRequestId,
        error: JSONRPCErrorError,
        enqueue_deadline: Option<tokio::time::Instant>,
        route: DeliveryRoute,
    ) -> std::result::Result<bool, ResponseEnqueueDeadlineExpired> {
        self.enqueue_error_on_route(
            request_context, request_id, error, enqueue_deadline, route, None,
        ).await
    }

    async fn enqueue_error_on_route(
        &self,
        request_context: Option<RequestContext>,
        request_id: ConnectionRequestId,
        error: JSONRPCErrorError,
        enqueue_deadline: Option<tokio::time::Instant>,
        route: DeliveryRoute,
        receipt: Option<OutgoingWriteReceipt>,
    ) -> std::result::Result<bool, ResponseEnqueueDeadlineExpired> {
        let resource_deadline = tokio::time::Instant::now() + RESOURCE_DELIVERY_TIMEOUT;
        let outgoing_message = OutgoingMessage::Error(OutgoingError {
            id: request_id.request_id,
            error,
        });
        self.send_outgoing_message_to_connection(
            request_context,
            request_id.connection_id,
            outgoing_message,
            receipt,
            enqueue_deadline.map_or(resource_deadline, |deadline| deadline.min(resource_deadline)),
            route,
        )
        .await
    }

    pub(super) async fn send_outgoing_message_to_connection(
        &self,
        request_context: Option<RequestContext>,
        connection_id: ConnectionId,
        message: OutgoingMessage,
        receipt: Option<OutgoingWriteReceipt>,
        enqueue_deadline: tokio::time::Instant,
        route: DeliveryRoute,
    ) -> std::result::Result<bool, ResponseEnqueueDeadlineExpired> {
        let delivery = TerminalRequestDelivery {
            outgoing: self,
            context: request_context.as_ref(),
            route: &route,
        };
        if route.failed.is_cancelled() || self.delivery_shutdown.is_cancelled() {
            delivery.finish();
            return Ok(false);
        }
        let message = match message {
            OutgoingMessage::Response(mut response) if route.remote_control => {
                match codex_app_server_transport::remote_control_response_size_error(&mut response) {
                    Some(error) => OutgoingMessage::Error(OutgoingError { id: response.id, error }),
                    None => OutgoingMessage::Response(response),
                }
            }
            message => message,
        };
        let is_error = if let OutgoingMessage::Error(error) = &message {
            if let Some(context) = request_context.as_ref() {
                let reason: String = error.error.message.chars().take(200).collect();
                tracing::info!(target: "codex_request_outcome", parent: &context.span,
                    outcome = "error", code = error.error.code, elapsed_ms = context.elapsed_ms(), %reason,
                    "{REQUEST_SETTLED}");
            }
            true
        } else {
            false
        };
        let request_span = request_context.as_ref().map(RequestContext::span);
        if let Some(span) = request_span.as_ref() {
            match &message {
                OutgoingMessage::Response(_) => {
                    span.record("app_server.outcome", "success");
                }
                OutgoingMessage::Error(error) => {
                    span.record("app_server.outcome", "error");
                    span.record("rpc.jsonrpc.error_code", error.error.code);
                    span.record("error.type", "jsonrpc");
                    span.record("otel.status_code", "ERROR");
                }
                _ => {}
            }
        }
        let envelope = OutgoingEnvelope::ToConnection {
            connection_id,
            message,
            write_complete_tx: receipt,
        };
        let send = async {
            if tokio::time::Instant::now() >= enqueue_deadline {
                return ResponseAdmission::Timeout;
            }
            let Ok(permit) = self.sender.reserve().await else {
                return ResponseAdmission::Closed;
            };
            let active = self.active_connections.lock().await;
            if !route.is_current(active.get(&connection_id)) || self.delivery_shutdown.is_cancelled() {
                return ResponseAdmission::Cancelled;
            }
            // Tokio can poll a ready inner future after expiry. Recheck at
            // the queue commit, even when there is no caller-provided deadline.
            if tokio::time::Instant::now() >= enqueue_deadline {
                return ResponseAdmission::Timeout;
            }
            permit.send(envelope);
            ResponseAdmission::Enqueued
        };
        let send = async {
            tokio::select! {
                biased;
                _ = route.failed.cancelled() => ResponseAdmission::Cancelled,
                _ = self.delivery_shutdown.cancelled() => ResponseAdmission::Cancelled,
                result = tokio::time::timeout_at(enqueue_deadline, send) => {
                    result.unwrap_or(ResponseAdmission::Timeout)
                }
            }
        };
        let send_result = if let Some(span) = request_span.as_ref() {
            send.instrument(span.clone()).await
        } else {
            send.await
        };
        if let Some(span) = request_span.as_ref() {
            span.record("app_server.delivery_outcome", send_result.as_str());
        }

        let enqueued = send_result == ResponseAdmission::Enqueued;
        if matches!(send_result, ResponseAdmission::Closed | ResponseAdmission::Timeout) {
            self.fail_captured_delivery(connection_id, &route).await;
        }
        if !is_error
            && let Some(context) = request_context.as_ref()
            && context.received.elapsed() >= SLOW_REQUEST
        {
            tracing::info!(target: "codex_request_outcome", parent: &context.span,
                outcome = "ok", elapsed_ms = context.elapsed_ms(), enqueued,
                "{REQUEST_SETTLED}");
        }
        // Keep the exact claim through either admission or route failure.
        delivery.finish();
        let message_kind = if is_error { "error" } else { "response" };
        match send_result {
            ResponseAdmission::Enqueued => Ok(true),
            ResponseAdmission::Cancelled => Ok(false),
            ResponseAdmission::Closed => {
                warn!(target: "codex_app_server_rpc::outgoing_message", ?connection_id, "output lane closed while enqueueing {message_kind}");
                Ok(false)
            }
            ResponseAdmission::Timeout => {
                warn!(target: "codex_app_server_rpc::outgoing_message", ?connection_id, "timed out enqueueing {message_kind}");
                Err(ResponseEnqueueDeadlineExpired)
            }
        }
    }
}
