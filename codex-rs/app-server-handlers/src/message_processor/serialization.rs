use super::InitializedClientMetadata;
use super::MAX_CONTROL_REQUEST_BYTES;
use super::MAX_ORDINARY_REQUEST_BYTES;
use super::MessageProcessor;
use codex_app_server_protocol_types::ClientRequest;
use codex_app_server_protocol_types::ClientRequestSerializationScope;
use codex_app_server_protocol_types::ExperimentalApi;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::OverloadReason;
use codex_app_server_protocol_types::experimental_required_message;
use codex_app_server_protocol_types::overloaded_error;
use codex_app_server_rpc::connection_session::ConnectionSessionState;
use codex_app_server_transport::serialized_request_bytes_up_to;
use codex_protocol::ThreadId;
use crate::error_code::internal_error;
use crate::error_code::invalid_request;
use crate::outgoing_message::ConnectionRequestId;
use crate::outgoing_message::RequestContext;
use crate::request_serialization::QueuedInitializedRequest;
use crate::request_serialization::RequestAdmission;
use crate::request_serialization::RequestSerializationAccess;
use crate::request_serialization::RequestSerializationQueueKey;
use crate::request_serialization::ThreadPreparationIdentity;
use crate::thread_state::ConnectionCapabilities;
use futures::FutureExt;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

const SERIALIZED_REQUEST_QUEUE_FULL_MESSAGE: &str = "Serialized request queue is full";
const THREAD_PATH_PREPARATION_DEADLINE: std::time::Duration = std::time::Duration::from_secs(2);

fn serialized_request_queue_overloaded() -> JSONRPCErrorError {
    overloaded_error(
        OverloadReason::SerializedRequestQueue,
        SERIALIZED_REQUEST_QUEUE_FULL_MESSAGE,
    )
}

// These handlers can transfer effects to blocking/durable owners. Keep their
// publication and reconciliation in the serialized request owner.
fn request_retains_settlement(request: &ClientRequest) -> bool {
    matches!(request,
            ClientRequest::ConfigValueWrite { .. } | ClientRequest::ConfigBatchWrite { .. }
            | ClientRequest::SkillsExtraRootsSet { .. } | ClientRequest::SkillsConfigWrite { .. }
            | ClientRequest::PluginInstall { .. } | ClientRequest::PluginUninstall { .. }
            | ClientRequest::PluginShareSave { .. }
            | ClientRequest::PluginShareCheckout { .. } | ClientRequest::PluginShareDelete { .. }
            | ClientRequest::MarketplaceAdd { .. } | ClientRequest::MarketplaceRemove { .. }
            | ClientRequest::ThreadStart { .. } | ClientRequest::ThreadFork { .. }
            | ClientRequest::ThreadResume { .. } | ClientRequest::ThreadInjectItems { .. })
            // Durable enable must settle live publication after committing.
            // Durable disable can retire this very connection before saving.
            || matches!(request, ClientRequest::RemoteControlEnable { params, .. }
                if !params.as_ref().is_some_and(|params| params.ephemeral))
            || matches!(request, ClientRequest::RemoteControlDisable { params, .. }
                if !params.as_ref().is_some_and(|params| params.ephemeral))
}

async fn observe_request_until_disconnect<T>(
    cancellation: &CancellationToken,
    retain_settlement: bool,
    future: impl Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        _ = cancellation.cancelled(), if !retain_settlement => None,
        result = future => Some(result),
    }
}

impl MessageProcessor {
    pub(super) async fn handle_client_request(
        self: &Arc<Self>,
        connection_request_id: ConnectionRequestId,
        codex_request: ClientRequest,
        session: Arc<ConnectionSessionState>,
        // `Some(...)` means the caller wants initialize to immediately mark the
        // connection outbound-ready. Websocket JSON-RPC calls pass `None` so
        // lib.rs can deliver connection-scoped initialize notifications first.
        outbound_initialized: Option<&AtomicBool>,
        mut request_context: RequestContext,
    ) -> Result<(), JSONRPCErrorError> {
        let connection_id = connection_request_id.connection_id;
        if matches!(&codex_request, ClientRequest::Initialize { .. }) {
            let bytes = serialized_request_bytes_up_to(&codex_request, MAX_CONTROL_REQUEST_BYTES);
            let bytes = bytes.saturating_add(
                request_context.retained_trace_bytes_up_to(MAX_CONTROL_REQUEST_BYTES.saturating_sub(bytes)),
            );
            if bytes > MAX_CONTROL_REQUEST_BYTES {
                return Err(invalid_request("initialize exceeds the 64 KiB limit"));
            }
            if !self.outgoing.admit_request_work(&mut request_context, bytes, false).await {
                return Err(overloaded_error(OverloadReason::SerializedRequestQueue,
                    "initialize outstanding request budget exhausted"));
            }
        }
        if let ClientRequest::Initialize { request_id, params } = codex_request {
            let connection_initialized = self
                .initialize_processor
                .initialize(
                    connection_id,
                    request_id,
                    params,
                    &session,
                    outbound_initialized,
                )
                .await?;
            if connection_initialized {
                self.thread_processor
                    .thread_state_manager
                    .connection_initialized(
                        connection_id,
                        ConnectionCapabilities {
                            request_attestation: session.request_attestation(),
                            experimental_api: session.experimental_api_enabled(),
                        },
                        &session.rpc_gate,
                        || {
                            if let Some(ready) = outbound_initialized {
                                ready.store(true, std::sync::atomic::Ordering::Release);
                            }
                        },
                    )
                    .await;
            }
            return Ok(());
        }

        self.dispatch_initialized_client_request(
            connection_request_id,
            codex_request,
            session,
            request_context,
        )
        .await
    }

    async fn dispatch_initialized_client_request(
        self: &Arc<Self>,
        connection_request_id: ConnectionRequestId,
        codex_request: ClientRequest,
        session: Arc<ConnectionSessionState>,
        mut request_context: RequestContext,
    ) -> Result<(), JSONRPCErrorError> {
        if !session.initialized() {
            return Err(invalid_request("Not initialized"));
        }
        if self.draining.load(std::sync::atomic::Ordering::Acquire)
            && matches!(
                &codex_request,
                ClientRequest::TurnStart { .. }
                    | ClientRequest::ThreadCompactStart { .. }
                    | ClientRequest::TurnCompact { .. }
                    | ClientRequest::ThreadStart { .. }
                    | ClientRequest::ThreadResume { .. }
                    | ClientRequest::ThreadFork { .. }
                    | ClientRequest::ThreadQueueStart { .. }
                    | ClientRequest::ThreadQueueAdd { .. }
                    | ClientRequest::ThreadShellCommand { .. }
            )
        {
            return Err(JSONRPCErrorError {
                code: -32000,
                message: "app-server is draining; retry new work after reconnecting".into(),
                data: Some(serde_json::json!({"kind": "server_draining", "retryable": true})),
            });
        }

        if let Some(reason) = codex_request.experimental_reason()
            && !session.experimental_api_enabled()
        {
            return Err(invalid_request(experimental_required_message(reason)));
        }
        let control = codex_request.is_control();
        let steering = matches!(&codex_request, ClientRequest::TurnSteer { .. });
        let max_request_bytes = MAX_ORDINARY_REQUEST_BYTES;
        let estimated_request_bytes = serialized_request_bytes_up_to(
            &(&codex_request, &connection_request_id.request_id),
            max_request_bytes,
        );
        let estimated_request_bytes = estimated_request_bytes.saturating_add(
            request_context.retained_trace_bytes_up_to(
                max_request_bytes.saturating_sub(estimated_request_bytes),
            ),
        );
        // Capacity released by other work cannot make an individually oversized
        // request fit. Report that separately from temporary admission pressure.
        let request_byte_limit = if control { MAX_CONTROL_REQUEST_BYTES } else { max_request_bytes };
        let request_too_large = estimated_request_bytes > request_byte_limit;
        if request_too_large
            || !self
                .outgoing
                .admit_request_work(&mut request_context, estimated_request_bytes, control)
                .await
        {
            self.initialize_processor.track_initialized_request(
                connection_request_id.connection_id,
                connection_request_id.request_id.clone(),
                &codex_request,
            );
            self.initialize_processor.track_initialized_request_error(
                connection_request_id.connection_id,
                connection_request_id.request_id.clone(),
            );
            if request_too_large {
                return Err(invalid_request(if control {
                    "control request exceeds the 64 KiB limit"
                } else {
                    "request exceeds the 16 MiB limit"
                }));
            }
            return Err(overloaded_error(
                OverloadReason::SerializedRequestQueue,
                "outstanding request budget exhausted; wait for accepted requests to finish",
            ));
        }
        let connection_id = connection_request_id.connection_id;
        self.initialize_processor.track_initialized_request(
            connection_id,
            connection_request_id.request_id.clone(),
            &codex_request,
        );

        let serialization_scope = codex_request.serialization_scope();
        let preparation_gate = Arc::clone(&session.rpc_gate);
        let error_id = connection_request_id.request_id.clone();
        // Capture the generation before the request can wait in preparation.
        // A control-lane startup interrupt revokes every earlier queued start.
        let turn_start_cancellation = match &codex_request {
            ClientRequest::TurnStart { params, .. } => {
                Some(self.turn_processor.turn_start_cancellation(&params.thread_id).await?)
            }
            ClientRequest::ThreadQueueStart { params, .. } => {
                Some(self.turn_processor.turn_start_cancellation(&params.thread_id).await?)
            }
            _ => None,
        };
        let thread_state_manager = &self.thread_processor.thread_state_manager;
        let direct_turn_start = match &codex_request {
            ClientRequest::TurnStart { params, .. } => {
                let thread_id = ThreadId::from_string(&params.thread_id)
                    .map_err(|error| invalid_request(format!("invalid thread ID: {error}")))?;
                Some(thread_state_manager.register_direct_turn_start(
                    connection_request_id.clone(),
                    thread_id,
                ))
            }
            _ => None,
        };
        let direct_turn_start_cancel = match &codex_request {
            ClientRequest::TurnStartCancel { params, .. } => {
                ThreadId::from_string(&params.thread_id).ok().and_then(|thread_id| {
                    thread_state_manager.bind_direct_turn_start_cancellation(
                        &ConnectionRequestId {
                            connection_id,
                            request_id: params.request_id.clone(),
                        },
                        thread_id,
                    )
                })
            },
            _ => None,
        };
        let resume_thread_id = match &codex_request {
            ClientRequest::ThreadResume { params, .. } => {
                ThreadId::from_string(&params.thread_id).ok()
            }
            _ => None,
        };
        let client_metadata = InitializedClientMetadata {
            app_server_client_name: session.app_server_client_name().map(str::to_string),
            client_version: session.client_version().map(str::to_string),
            supports_openai_form_elicitation: session.supports_openai_form_elicitation(),
            rpc_gate: Arc::clone(&session.rpc_gate),
            turn_start_cancellation,
            direct_turn_start,
            direct_turn_start_cancel,
            mobile_observation_id: request_context.mobile_observation_id().map(str::to_string),
            prepared_thread_id: None,
        };
        let admission_error_request_id = connection_request_id.request_id.clone();
        let error_request_id = connection_request_id.clone();
        let rpc_gate = Arc::clone(&session.rpc_gate);
        let rpc_cancellation = rpc_gate.cancellation_token();
        let handler_rpc_gate = Arc::clone(&rpc_gate);
        let retain_settlement = request_retains_settlement(&codex_request);
        let processor = Arc::clone(self);
        let span = request_context.span();
        let queue_observation = request_context.mobile_observation_id().map(|operation| {
            codex_protocol::timing::observations::Span::start(
                "rpc_queued", "", "", operation, serde_json::Value::Null)
        });
        let make_request = move |prepared_thread_id| QueuedInitializedRequest::new_with_estimated_bytes(
            rpc_gate,
            estimated_request_bytes,
            async move {
                if rpc_cancellation.is_cancelled() { return; }
                if let Some(observation) = queue_observation {
                    observation.finish("started", serde_json::Value::Null);
                }
                let processor_for_request = Arc::clone(&processor);
                if let Some(result) = observe_request_until_disconnect(
                    &rpc_cancellation,
                    retain_settlement,
                    AssertUnwindSafe(processor_for_request.handle_initialized_client_request(
                        connection_request_id,
                        codex_request,
                        request_context,
                        InitializedClientMetadata {
                            rpc_gate: handler_rpc_gate,
                            prepared_thread_id,
                            ..client_metadata
                        },
                    ))
                    .catch_unwind(),
                ).await {
                    match result {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => {
                            processor.outgoing.send_error(error_request_id, error).await;
                        }
                        Err(_) => {
                            processor.outgoing.send_error(
                                error_request_id,
                                internal_error("initialized request handler panicked"),
                            ).await;
                        }
                    }
                }
            }
            .instrument(span),
        ).retain_settlement(retain_settlement);

        if let Some(scope) = serialization_scope {
            // A loaded explicit resume ID already owns the handler's live path.
            // Probe without waiting on the thread map: a cold or contended
            // lookup must keep its ordered path ticket and resolve as before.
            let (scope, prepared_thread_id) = if !control
                && !steering
                && matches!(&scope, ClientRequestSerializationScope::ThreadPath { .. })
                && let Some(thread_id) = resume_thread_id
                && self
                    .thread_manager
                    .get_thread(thread_id)
                    .now_or_never()
                    .is_some_and(|result| result.is_ok())
            {
                (
                    ClientRequestSerializationScope::Thread { thread_id: thread_id.to_string() },
                    Some(thread_id),
                )
            } else {
                (scope, None)
            };
            if !control
                && !steering
                && matches!(&scope, ClientRequestSerializationScope::Thread { .. })
            {
                let (key, access) = RequestSerializationQueueKey::try_from_scope(connection_id, scope)
                    .await
                    .map_err(|error| invalid_request(format!(
                        "thread request preparation failed before dispatch: {error}"
                    )))?;
                let processor = Arc::clone(self);
                let deferred_key = key.clone();
                let deferred_error_id = admission_error_request_id.clone();
                let admission = self
                    .request_serialization_queues
                    .enqueue_known_thread(key, make_request(prepared_thread_id), move |request| {
                        QueuedInitializedRequest::new_with_estimated_bytes(
                            preparation_gate,
                            estimated_request_bytes,
                            async move {
                                processor.publish_prepared_request(
                                    deferred_key,
                                    access,
                                    request,
                                    ConnectionRequestId {
                                        connection_id,
                                        request_id: deferred_error_id,
                                    },
                                ).await;
                            },
                        )
                    })
                    .await;
                if matches!(admission, RequestAdmission::Rejected(_)) {
                    self.initialize_processor.track_initialized_request_error(
                        connection_id,
                        admission_error_request_id,
                    );
                    return Err(serialized_request_queue_overloaded());
                }
                return Ok(());
            }

            let path_preparation = matches!(&scope, ClientRequestSerializationScope::ThreadPath { .. });
            let identity_ticket = ThreadPreparationIdentity::default();
            let preparation_processor = Arc::clone(self);
            let preparation_rejected_request_id = admission_error_request_id.clone();
            let preparation_cancellation = preparation_gate.cancellation_token();
            // The path may alias any thread. Resolve path tickets concurrently,
            // publish them in arrival order, and release a cancelled ticket
            // without waiting for the bounded store worker to finish.
            let resolution = match scope {
                ClientRequestSerializationScope::ThreadPath { path } => {
                    let processor = Arc::clone(self);
                    let deadline = tokio::time::Instant::now() + THREAD_PATH_PREPARATION_DEADLINE;
                    let identity = identity_ticket.clone();
                    let resolver = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
                        let resolution = tokio::time::timeout_at(deadline, async {
                            // A loaded explicit resume ID already determines the
                            // queue key. Probe before entering the bounded I/O
                            // pool; the handler still validates path and identity.
                            if let Some(thread_id) = resume_thread_id
                                && processor.thread_manager.get_thread(thread_id).await.is_ok()
                            {
                                return Ok(thread_id);
                            }
                            processor.thread_processor.prepare_thread_path_identity(
                                path,
                                resume_thread_id,
                            ).await
                        }).await;
                        let resolution = match resolution {
                            Ok(result) if tokio::time::Instant::now() < deadline => result,
                            _ => Err(invalid_request(
                                "thread path preparation timed out; request not dispatched",
                            )),
                        };
                        identity.settle(resolution.as_ref().ok().map(ToString::to_string));
                        resolution
                    }));
                    futures::future::Either::Left(async move {
                        let thread_id = resolver.await.map_err(|error| {
                            internal_error(format!("thread request preparation failed: {error}"))
                        })??;
                        Ok((
                            RequestSerializationQueueKey::Thread { thread_id: thread_id.to_string() },
                            RequestSerializationAccess::Exclusive,
                            Some(thread_id),
                        ))
                    })
                }
                scope => futures::future::Either::Right(async move {
                    RequestSerializationQueueKey::try_from_scope(connection_id, scope)
                        .await
                        .map(|(key, access)| (key, access, None))
                        .map_err(|error| invalid_request(format!(
                            "thread request preparation failed before dispatch: {error}"
                        )))
                }),
            };
            let prepare = async move {
                let result = tokio::select! {
                    biased;
                    _ = preparation_cancellation.cancelled() => return,
                    result = resolution => result,
                };
                let (key, access, prepared_thread_id) = match result {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        preparation_processor
                            .initialize_processor
                            .track_initialized_request_error(
                                connection_id,
                                admission_error_request_id,
                            );
                        preparation_processor
                            .outgoing
                            .queue_error(
                                ConnectionRequestId {
                                    connection_id,
                                    request_id: error_id,
                                },
                                error,
                            )
                            .await;
                        return;
                    }
                };
                // Steering targets an already active turn and validates its ID
                // in core. It must not wait for an unrelated thread mutation or
                // an unresolved path ticket, but still keeps bounded payloads.
                let key = if steering {
                    RequestSerializationQueueKey::Steering(Box::new(key))
                } else {
                    key
                };
                let access = if control && access == RequestSerializationAccess::Exclusive {
                    RequestSerializationAccess::OrderedControl
                } else {
                    access
                };
                preparation_processor.publish_prepared_request(
                    key,
                    access,
                    make_request(prepared_thread_id),
                    ConnectionRequestId { connection_id, request_id: error_id },
                ).await;
            };
            if path_preparation {
                let prepare = QueuedInitializedRequest::new_with_estimated_bytes(
                    preparation_gate,
                    estimated_request_bytes,
                    prepare,
                ).with_preparation_identity(identity_ticket);
                if matches!(
                    self.request_serialization_queues
                        .enqueue_thread_path_preparation(prepare)
                        .await,
                    RequestAdmission::Rejected(_)
                ) {
                    self.initialize_processor.track_initialized_request_error(
                        connection_id,
                        preparation_rejected_request_id,
                    );
                    return Err(serialized_request_queue_overloaded());
                }
            } else {
                prepare.await;
            }
        } else {
            tokio::spawn(async move {
                make_request(None).run().await;
            });
        }
        Ok(())
    }

    async fn publish_prepared_request(
        self: &Arc<Self>,
        key: RequestSerializationQueueKey,
        access: RequestSerializationAccess,
        request: QueuedInitializedRequest,
        request_id: ConnectionRequestId,
    ) {
        if matches!(
            self.request_serialization_queues.enqueue(key, access, request).await,
            RequestAdmission::Rejected(_)
        ) {
            self.initialize_processor.track_initialized_request_error(
                request_id.connection_id,
                request_id.request_id.clone(),
            );
            self.outgoing.queue_error(request_id, serialized_request_queue_overloaded()).await;
        }
    }
}
