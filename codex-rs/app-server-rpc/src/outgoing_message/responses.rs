mod terminal_delivery;

use super::ConnectionRequestId;
use super::DeliveryRoute;
use super::LOCAL_OPERATION_PREFIX;
use super::OutgoingEnvelope;
use super::OutgoingError;
use super::OutgoingMessage;
use super::OutgoingMessageSender;
use super::OutgoingResponse;
use super::OutgoingWriteReceipt;
use super::RESOURCE_DELIVERY_TIMEOUT;
use super::RequestContext;
use super::RoutePublicationFence;
use super::ThreadScopedOutgoingMessageSender;
use std::sync::atomic::Ordering;

use codex_app_server_protocol_types::ClientResponsePayload;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::Result;
use codex_protocol::ThreadId;
use tokio::sync::mpsc;
use tracing::Instrument;
use tracing::warn;

use crate::error_code::internal_error;

// Only the remote wire value receives the optional compatibility fields.
fn project_remote_response(
    response: &ClientResponsePayload,
    value: &mut Result,
) -> serde_json::Result<()> {
    use codex_app_server_protocol_types::LegacySandboxPolicy;

    let (profile, cwd) = match response {
        ClientResponsePayload::ThreadStart(r) => (&r.permission_profile, &r.cwd),
        ClientResponsePayload::ThreadResume(r) => (&r.permission_profile, &r.cwd),
        ClientResponsePayload::ThreadFork(r) => (&r.permission_profile, &r.cwd),
        ClientResponsePayload::GetAccount(_) | ClientResponsePayload::GetAuthStatus(_) => {
            value["requiresOpenaiAuth"] = true.into();
            return Ok(());
        }
        _ => return Ok(()),
    };
    value["sandbox"] = serde_json::to_value(LegacySandboxPolicy::for_remote(profile, cwd))?;
    Ok(())
}

impl DeliveryRoute {
    // Both committed resumes and ordinary replies must project the same wire
    // shape before size checks, without changing the typed analytics payload.
    fn project_response(
        &self,
        response: ClientResponsePayload,
        id: RequestId,
    ) -> serde_json::Result<(RequestId, Result, Option<ClientResponsePayload>)> {
        let (id, mut value, payload) =
            response.into_projected_jsonrpc_parts(id, self.experimental_api_enabled)?;
        if self.remote_control && let Some(response) = &payload {
            project_remote_response(response, &mut value)?;
        }
        Ok((id, value, payload))
    }
}

struct ResponseEnqueueCutoff {
    deadline: tokio::time::Instant,
    context: Option<RequestContext>,
    route: Option<DeliveryRoute>,
}

struct ResponseEnqueueDeadlineExpired;

/// A dropped terminal send cannot leave its exact incoming request claimed.
/// The captured route token belongs to this connection generation only.
struct TerminalRequestDelivery<'a> {
    outgoing: &'a OutgoingMessageSender,
    context: Option<&'a RequestContext>,
    route: &'a DeliveryRoute,
}

impl TerminalRequestDelivery<'_> {
    fn finish(mut self) {
        self.outgoing.finish_request_context(self.context.take());
    }

    fn transfer(mut self) {
        self.context = None;
    }
}

impl Drop for TerminalRequestDelivery<'_> {
    fn drop(&mut self) {
        if let Some(context) = self.context.take() {
            self.outgoing.remove_request_context(context, || self.route.fail());
        }
    }
}

impl ThreadScopedOutgoingMessageSender {
    pub async fn send_response<T>(&self, request_id: ConnectionRequestId, response: T)
    where
        T: Into<ClientResponsePayload>,
    {
        self.outgoing.send_response(request_id, response).await;
    }

    pub async fn send_response_before<T>(
        &self,
        request_id: ConnectionRequestId,
        response: T,
        deadline: tokio::time::Instant,
    ) where
        T: Into<ClientResponsePayload>,
    {
        let observation = codex_protocol::timing::observations::Span::start_queued(
            "bounded_response", &self.thread_id.to_string(), "", "",
            serde_json::json!({"connection_id":request_id.connection_id.0,
                "request_id":request_id.request_id, "boundary":"server_response_attempt_not_client_receipt"}));
        let mut context = None;
        let mut route = None;
        let result = tokio::time::timeout_at(deadline, async {
            context = self.outgoing.request_context(&request_id);
            route = self.outgoing.request_delivery_route(&request_id, context.as_ref()).await;
            self.outgoing
                .send_response_as_inner(
                    request_id.clone(),
                    response,
                    /*thread_originator*/ None,
                    /*receipt*/ None,
                    Some(ResponseEnqueueCutoff {
                        deadline,
                        context: context.clone(),
                        route: route.clone(),
                    }),
                )
                .await
        })
        .await;
        if !matches!(result, Ok(Ok(_))) {
            // Cleanup for either deadline path must run outside the timeout.
            if let Some(route) = &route {
                self.outgoing.fail_captured_delivery(request_id.connection_id, route).await;
            } else {
                // The deadline may expire during context or route lookup,
                // before the response path can capture its delivery token.
                // Connection IDs are allocated once for each connection.
                self.outgoing.fail_connection_delivery(request_id.connection_id).await;
            }
            self.outgoing.finish_request_context(context.as_ref());
            observation.finish("deadline_expired", serde_json::Value::Null);
        } else {
            observation.finish("owner_returned", serde_json::Value::Null);
        }
    }
}

fn response_not_serialized(error: &impl std::fmt::Display) -> String {
    format!("failed to serialize response: {error}")
}

impl OutgoingMessageSender {
    pub async fn send_response<T>(&self, request_id: ConnectionRequestId, response: T)
    where
        T: Into<ClientResponsePayload>,
    {
        let _ = self
            .send_response_as_inner(
                request_id,
                response,
                /*thread_originator*/ None,
                /*receipt*/ None,
                /*cutoff*/ None,
            )
            .await;
    }

    /// Enqueue without waiting for the requester route. The returned fence
    /// belongs to the resource owner, not the request dispatcher.
    pub async fn send_response_with_publication_fence<T>(
        &self,
        request_id: ConnectionRequestId,
        response: T,
    ) -> Option<RoutePublicationFence>
    where
        T: Into<ClientResponsePayload>,
    {
        let (receipt, fence) = self.publication_fence(/*allow_filtering*/ false);
        let result = self
            .send_response_as_inner(
                request_id,
                response,
                /*thread_originator*/ None,
                receipt,
                /*cutoff*/ None,
            )
            .await;
        matches!(result, Ok(true)).then_some(fence)
    }

    pub async fn send_response_with_thread_originator<T>(
        &self,
        request_id: ConnectionRequestId,
        response: T,
        thread_originator: String,
    ) where
        T: Into<ClientResponsePayload>,
    {
        let _ = self
            .send_response_as_inner(
                request_id,
                response,
                Some(thread_originator),
                /*receipt*/ None,
                /*cutoff*/ None,
            )
            .await;
    }

    pub async fn send_response_as(
        &self,
        request_id: ConnectionRequestId,
        response: ClientResponsePayload,
    ) {
        let _ = self
            .send_response_as_inner(
                request_id,
                response,
                /*thread_originator*/ None,
                /*receipt*/ None,
                /*cutoff*/ None,
            )
            .await;
    }

    /// Reserve response capacity, then prepare (without publishing) the
    /// subscription and routing changes. One delivery deadline owns both waits.
    pub async fn send_resume_response_with_commit<F, G>(
        &self,
        request_id: ConnectionRequestId,
        response: codex_app_server_protocol_types::ThreadResumeResponse,
        thread_originator: String,
        dynamic_tool_thread_id: Option<ThreadId>,
        prepare: impl std::future::Future<Output = std::result::Result<Option<F>, JSONRPCErrorError>>,
    ) -> bool
    where
        F: FnOnce() -> G,
    {
        let request_context = self.request_context(&request_id);
        let Some(route) = self.request_delivery_route(&request_id, request_context.as_ref()).await
            .filter(|route| route.initialized.load(Ordering::Acquire))
            .filter(|_| !self.delivery_shutdown.is_cancelled())
        else {
            self.finish_request_context(request_context.as_ref());
            return false;
        };
        let deadline = tokio::time::Instant::now() + RESOURCE_DELIVERY_TIMEOUT;
        let response = ClientResponsePayload::from(response);
        let serialization_start = Self::resume_serialization_start(true);
        let serialized = route.project_response(response, request_id.request_id.clone());
        let serialization_timing = serialization_start.map(|start| (start, codex_protocol::timing::process_monotonic_ns(), serialized.is_ok()));
        let (id, result, analytics_response) = match serialized {
            Ok(parts) => parts,
            Err(error) => {
                let _ = self.send_error_on_route(
                    request_context,
                    request_id,
                    internal_error(response_not_serialized(&error)),
                    Some(deadline),
                    route,
                ).await;
                return false;
            }
        };
        let mut outgoing_response = OutgoingResponse {
            id,
            result,
            retryable_history_page: false,
        };
        if route.remote_control && let Some(error) =
            codex_app_server_transport::remote_control_response_size_error(&mut outgoing_response)
        {
            let _ = self.send_error_on_route(request_context, request_id, error, Some(deadline), route).await;
            return false;
        }
        Self::record_resume_serialization(request_context.as_ref(), serialization_timing);
        let response_observation = Self::observe_local_resume_response(request_context.as_ref());
        let delivery = TerminalRequestDelivery {
            outgoing: self,
            context: request_context.as_ref(),
            route: &route,
        };
        #[expect(
            clippy::await_holding_invalid_type,
            reason = "Retain staged subscription and active-route fences until the enqueue"
        )]
        let prepare_admission = async {
            let permit = self.sender.reserve().await?;
            if tokio::time::Instant::now() >= deadline {
                return Ok(None);
            }
            let subscription = prepare.await;
            // Retain the active -> dynamic owners order used by disconnect
            // and fresh calls, but do not mutate either owner during preparation.
            let active = self.active_connections.lock().await;
            if !route.is_current(active.get(&request_id.connection_id))
                || !route.initialized.load(Ordering::Acquire)
            {
                return Ok(None);
            }
            let owners = if matches!(&subscription, Ok(Some(_))) && dynamic_tool_thread_id.is_some() {
                Some(self.dynamic_tool_owners.lock().await)
            } else {
                None
            };
            Ok::<_, mpsc::error::SendError<()>>(Some((permit, subscription, active, owners)))
        };
        let admit = async {
            tokio::select! {
                biased;
                _ = self.delivery_shutdown.cancelled() => None,
                _ = route.failed.cancelled() => None,
                result = tokio::time::timeout_at(deadline, prepare_admission) => Some(result),
            }
        };
        let prepared = if let Some(context) = request_context.as_ref() {
            admit.instrument(context.span()).await
        } else {
            admit.await
        };
        let committed = match prepared {
            Some(Ok(Ok(Some((permit, subscription, active, mut owners)))))
                if tokio::time::Instant::now() < deadline
                    && route.initialized.load(Ordering::Acquire)
                    && !self.delivery_shutdown.is_cancelled()
                    && !route.failed.is_cancelled() =>
            {
                let (message, commit_guard) = match subscription {
                    Ok(Some(publish_subscription)) => {
                        if let (Some(thread_id), Some(owners)) =
                            (dynamic_tool_thread_id, owners.as_mut())
                        {
                            owners.insert(thread_id, request_id.connection_id);
                        }
                        (
                            Some(OutgoingMessage::Response(outgoing_response)),
                            Some(publish_subscription()),
                        )
                    }
                    Ok(None) => (None, None),
                    Err(error) => (
                        Some(OutgoingMessage::Error(OutgoingError { id: outgoing_response.id, error })),
                        None,
                    ),
                };
                let committed = commit_guard.is_some();
                if let Some(message) = message {
                    permit.send(OutgoingEnvelope::ToConnection {
                        connection_id: request_id.connection_id,
                        message,
                        write_complete_tx: None,
                    });
                    drop((commit_guard, owners, active));
                    if let Some(observation) = response_observation {
                        observation.finish(
                            if committed { "enqueued" } else { "error_enqueued" },
                            serde_json::Value::Null,
                        );
                    }
                }
                committed
            }
            outcome => {
                // Release any prepared guards and ingress capacity before
                // failing the exact route. No subscription was published.
                drop(outcome);
                if !self.delivery_shutdown.is_cancelled() && !route.failed.is_cancelled() {
                    let timed_out = tokio::time::Instant::now() >= deadline;
                    if timed_out || self.sender.is_closed() {
                        warn!(target: "codex_app_server_rpc::outgoing_message", connection_id = ?request_id.connection_id, timed_out,
                            "failed to enqueue resume response");
                        self.fail_captured_delivery(request_id.connection_id, &route).await;
                    }
                }
                false
            }
        };
        if committed && let Some(response) = analytics_response {
            self.analytics_events_client
                .track_response_with_thread_originator(
                    request_id.connection_id.0,
                    request_id.request_id,
                    response,
                    thread_originator,
                );
        }
        delivery.finish();
        committed
    }

    fn resume_serialization_start(resume_response: bool) -> Option<u128> {
        (resume_response && codex_protocol::timing::observations::enabled())
            .then(codex_protocol::timing::process_monotonic_ns)
    }

    fn record_resume_serialization(
        context: Option<&RequestContext>,
        timing: Option<(u128, u128, bool)>,
    ) {
        if let (Some(operation), Some((start_ns, end_ns, encoded))) = (
            context.and_then(RequestContext::mobile_observation_id).filter(|id| id.starts_with(LOCAL_OPERATION_PREFIX)),
            timing,
        ) {
            let _ = codex_protocol::timing::observations::record(
                "thread_resume_response_serialization", "", "", operation,
                serde_json::json!({
                    "start_ns": start_ns, "end_ns": end_ns, "encoded": encoded,
                    "boundary": "response_projection_not_transport_frame"
                }),
            );
        }
    }

    fn observe_local_resume_response(
        context: Option<&RequestContext>,
    ) -> Option<codex_protocol::timing::observations::Span> {
        context
            .and_then(RequestContext::mobile_observation_id)
            .filter(|id| id.starts_with(LOCAL_OPERATION_PREFIX))
            .map(|operation| {
                codex_protocol::timing::observations::Span::start(
                    "local_rpc_response",
                    "",
                    "",
                    operation,
                    serde_json::json!({"boundary": "resume_response_owner_not_peer_receipt"}),
                )
            })
    }

    fn track_response_payload(
        &self,
        request_id: &ConnectionRequestId,
        response: ClientResponsePayload,
        thread_originator: Option<String>,
    ) {
        match thread_originator {
            Some(thread_originator) => self.analytics_events_client.track_response_with_thread_originator(
                request_id.connection_id.0,
                request_id.request_id.clone(),
                response,
                thread_originator,
            ),
            None => self.analytics_events_client.track_response(
                request_id.connection_id.0,
                request_id.request_id.clone(),
                response,
            ),
        }
    }

    async fn send_response_as_inner(
        &self,
        request_id: ConnectionRequestId,
        response: impl Into<ClientResponsePayload>,
        thread_originator: Option<String>,
        receipt: Option<OutgoingWriteReceipt>,
        cutoff: Option<ResponseEnqueueCutoff>,
    ) -> std::result::Result<bool, ResponseEnqueueDeadlineExpired> {
        let connection_id = request_id.connection_id;
        let resource_deadline = tokio::time::Instant::now() + RESOURCE_DELIVERY_TIMEOUT;
        let (request_context, enqueue_deadline, route) = match cutoff {
            Some(cutoff) => (
                cutoff.context,
                resource_deadline.min(cutoff.deadline),
                cutoff.route,
            ),
            None => {
                let context = self.request_context(&request_id);
                let route = self.request_delivery_route(&request_id, context.as_ref()).await;
                (context, resource_deadline, route)
            }
        };
        // Initialize responses are valid before the route's initialized bit;
        // an absent or retired route is not.
        let Some(route) = route.filter(|route| !route.failed.is_cancelled())
            .filter(|_| !self.delivery_shutdown.is_cancelled())
        else {
            // Analytics consumes only the typed response summary, not the
            // transport projection. Preserve it for undeliverable results.
            self.track_response_payload(&request_id, response.into(), thread_originator);
            self.finish_request_context(request_context.as_ref());
            return Ok(false);
        };
        if tokio::time::Instant::now() >= enqueue_deadline {
            let delivery = TerminalRequestDelivery {
                outgoing: self,
                context: request_context.as_ref(),
                route: &route,
            };
            self.fail_captured_delivery(connection_id, &route).await;
            delivery.finish();
            return Err(ResponseEnqueueDeadlineExpired);
        }
        let response = response.into();
        let retryable_history_page = matches!(&response, ClientResponsePayload::ThreadTurnsList(_));
        let resume_response = matches!(&response, ClientResponsePayload::ThreadResume(_));
        let serialization_start = Self::resume_serialization_start(resume_response);
        let serialized = route.project_response(response, request_id.request_id.clone());
        let serialization_timing = serialization_start.map(|start| (start, codex_protocol::timing::process_monotonic_ns(), serialized.is_ok()));
        let serialized_response = serialized.map(|(id, result, response)| {
            if let Some(response) = response {
                self.track_response_payload(&request_id, response, thread_originator);
            }
            (id, result)
        });
        Self::record_resume_serialization(request_context.as_ref(), serialization_timing);
        let response_observation = resume_response
            .then(|| Self::observe_local_resume_response(request_context.as_ref()))
            .flatten();

        let enqueued = match serialized_response {
            Ok((id, result)) => {
                let outgoing_message = OutgoingMessage::Response(OutgoingResponse {
                    id,
                    result,
                    retryable_history_page,
                });
                self.send_outgoing_message_to_connection(
                    request_context,
                    connection_id,
                    outgoing_message,
                    receipt,
                    enqueue_deadline,
                    route,
                )
                .await?
            }
            Err(err) => {
                self.send_error_on_route(
                    request_context,
                    request_id,
                    internal_error(response_not_serialized(&err)),
                    Some(enqueue_deadline),
                    route,
                )
                .await?;
                false
            }
        };
        if let Some(observation) = response_observation {
            observation.finish("owner_returned_not_peer_receipt", serde_json::Value::Null);
        }
        Ok(enqueued)
    }
}
