use super::MAX_CONTROL_REQUEST_BYTES;
use super::MAX_ORDINARY_REQUEST_BYTES;
use super::MessageProcessor;
use super::removed_requests::removed_request_hint;
use codex_app_server_protocol_types::ClientRequest;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::JSONRPCRequest;
use codex_app_server_rpc::connection_session::ConnectionSessionState;
use codex_app_server_transport::serialized_request_bytes_up_to;
use codex_protocol::protocol::W3cTraceContext;
use crate::error_code::invalid_request;
use crate::outgoing_message::ConnectionId;
use crate::outgoing_message::ConnectionRequestId;
use crate::outgoing_message::LOCAL_OPERATION_PREFIX;
use crate::outgoing_message::RequestContext;
use crate::request_processors::FsRequestProcessor;
use crate::transport::AppServerTransport;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

const CONTROL_ENVELOPE_TOO_LARGE: &str =
    "control envelope exceeds the 64 KiB limit; request not admitted";
pub(super) const REQUEST_TOO_LARGE: &str = "request exceeds the 16 MiB limit";

/// The answer to a request that no idle moment could admit.
pub fn request_too_large() -> JSONRPCErrorError {
    invalid_request(REQUEST_TOO_LARGE)
}

// Match the transport's ID bound for rejections. Rejected requests never
// retain a large caller-supplied method or trace in the reserved error lane.
const MAX_RAW_REJECTION_METADATA_BYTES: usize = 64 * 1024;

fn bounded_decode_diagnostic(error: impl std::fmt::Display, fallback: &'static str) -> String {
    struct BoundedString(String);

    impl std::fmt::Write for BoundedString {
        fn write_str(&mut self, value: &str) -> std::fmt::Result {
            // Even worst-case JSON escaping keeps this diagnostic small.
            const MAX_BYTES: usize = 4096;
            if value.len() > MAX_BYTES.saturating_sub(self.0.len()) {
                return Err(std::fmt::Error);
            }
            self.0.push_str(value);
            Ok(())
        }
    }

    let mut text = BoundedString(String::new());
    if std::fmt::write(&mut text, format_args!("{error}")).is_ok() {
        text.0
    } else {
        fallback.to_string()
    }
}

fn unknown_client_request(method: &str) -> JSONRPCErrorError {
    if let Some(hint) = removed_request_hint(method) {
        let mut error = crate::error_code::method_not_found(format!("KD4 no longer has {method}: {hint}"));
        error.data = Some(serde_json::json!({"reason": "methodRemoved", "retryable": false}));
        return error;
    }
    crate::error_code::method_not_found(bounded_decode_diagnostic(
        format_args!("Unknown method: {method}"),
        "Unknown method",
    ))
}

fn deserialize_client_request(request: JSONRPCRequest) -> Result<ClientRequest, JSONRPCErrorError> {
    let invalid_file_target = matches!(request.method.as_str(), "fs/readFile" | "fs/readFileRange")
        && request.params.as_ref().and_then(|params| params.get("path"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|path| !codex_app_server_protocol_types::is_absolute_fs_wire_path(path));
    ClientRequest::decode_jsonrpc(request).map_err(|error| match error {
        codex_app_server_protocol_types::ClientRequestDecodeError::UnknownMethod(method) => {
            unknown_client_request(&method)
        }
        codex_app_server_protocol_types::ClientRequestDecodeError::InvalidParams { .. } => {
            if invalid_file_target {
                let mut error = crate::error_code::invalid_params(
                    "path must be absolute on this host; use the host-provided path, not its display label",
                );
                error.data = Some(serde_json::json!({
                    "reason": "fsPathRequiresHostAbsolutePath",
                    "retryable": false,
                }));
                return error;
            }
            crate::error_code::invalid_params(bounded_decode_diagnostic(error, "Invalid parameters"))
        }
    })
}

fn start_raw_request_admission(operation: &str) -> codex_protocol::timing::observations::Span {
    codex_protocol::timing::observations::Span::start(
        if operation.starts_with(LOCAL_OPERATION_PREFIX) {
            "local_rpc_admission"
        } else {
            "mobile_rpc_admission"
        },
        "",
        "",
        operation,
        serde_json::json!({"boundary":"decode_and_dispatch_not_handler_completion"}),
    )
}

fn finish_raw_request_admission(
    observation: Option<codex_protocol::timing::observations::Span>,
    result: Result<(), &JSONRPCErrorError>,
    method: Option<String>,
) {
    if let Some(observation) = observation {
        let error_code = result.as_ref().err().map(|error| error.code);
        let mut facts = serde_json::json!({"error_code":error_code});
        if error_code == Some(codex_app_server_protocol_types::METHOD_NOT_FOUND_ERROR_CODE) {
            facts["unimplemented_method"] = serde_json::json!(method);
        } else if let Err(error) = &result
            && let Some(method) = method.as_deref()
            && let Some(field) = codex_app_server_protocol_types::refused_field(method, &error.message)
        {
            facts["refused_field"] = serde_json::json!(field);
        }
        observation.finish(
            if result.is_ok() { "dispatched_or_initialized" } else { "rejected" },
            facts,
        );
    }
}

impl MessageProcessor {
    pub async fn process_request(
        self: &Arc<Self>,
        connection_id: ConnectionId,
        mut request: JSONRPCRequest,
        transport: &AppServerTransport,
        session: Arc<ConnectionSessionState>,
    ) {
        let request_method = request.method.as_str();
        // Only the transport owner can establish a remote-control connection.
        // Never infer phone provenance from a self-reported client name.
        let observe = codex_protocol::timing::observations::enabled();
        let file_read = matches!(request_method, "fs/readFile" | "fs/readFileRange");
        let remote = (observe || file_read)
            && self.outgoing.connection_is_remote_control(connection_id).await;
        let remote_observation = observe && remote;
        let local_observation = observe
            && matches!(transport, AppServerTransport::Stdio)
            && matches!(
                request_method,
                "thread/list"
                    | "thread/search"
                    | "thread/read"
                    | "thread/resume"
                    | "thread/turns/list"
                    | "thread/items/list"
                    | "thread/queue/list"
                    | "thread/queue/add"
                    | "thread/metadata/update"
                    | "turn/start"
                    | "config/read"
                    | "hooks/list"
                    | "fs/getMetadata"
            );
        let mobile_observation_id = if remote_observation || local_observation {
            let operation = if remote_observation {
                uuid::Uuid::now_v7().to_string()
            } else {
                format!("{LOCAL_OPERATION_PREFIX}{}", uuid::Uuid::now_v7())
            };
            let method = ClientRequest::canonical_method_name(request_method).unwrap_or("other");
            let _ = codex_protocol::timing::observations::record(
                if remote_observation { "mobile_rpc_received" } else { "local_rpc_received" }, "", "", &operation,
                serde_json::json!({"schema_version":1, "connection_id":connection_id.0,
                    "method":method, "boundary":if remote_observation { "remote_control_server_ingress_not_phone_tap" } else { "local_server_ingress" },
                    "request_key_sha256":codex_app_server_transport::rpc_request_key_v1(&request.id),
                    "request_key_version":1,
                    "file_path_facts":(remote_observation && request_method == "fs/readFile").then(|| {
                        let params = request.params.as_ref();
                        let path = params.and_then(|params| params.get("path"));
                        let mut facts = FsRequestProcessor::file_path_facts(
                            path.and_then(serde_json::Value::as_str));
                        facts["params_is_object"] = serde_json::json!(params.is_some_and(serde_json::Value::is_object));
                        facts["path_present"] = serde_json::json!(path.is_some());
                        facts["path_is_absolute"] = serde_json::json!(path.and_then(serde_json::Value::as_str)
                            .map(codex_app_server_protocol_types::is_absolute_fs_wire_path));
                        facts
                    }),
                    "directory_path_facts":(remote_observation && request_method == "fs/readDirectory").then(|| {
                        FsRequestProcessor::directory_path_facts(request.params.as_ref()
                            .and_then(|params| params.get("path"))
                            .and_then(serde_json::Value::as_str))
                    })}),
            );
            Some(operation)
        } else {
            None
        };
        // The typed work budget runs only after decoding. Bound every raw
        // envelope, including unknown methods and invalid parameters, before
        // copying request IDs or trace data into a registered context.
        let control_envelope = request_method == "initialize"
            || codex_app_server_protocol_types::client_request_is_control(request_method);
        let request_limit = if control_envelope {
            MAX_CONTROL_REQUEST_BYTES
        } else {
            MAX_ORDINARY_REQUEST_BYTES
        };
        let raw_bytes = serialized_request_bytes_up_to(&request, request_limit);
        if raw_bytes > request_limit {
            if let Some(operation) = mobile_observation_id.as_deref() {
                let _ = codex_protocol::timing::observations::record(
                    if operation.starts_with(LOCAL_OPERATION_PREFIX) { "local_rpc_rejected" } else { "mobile_rpc_rejected" }, "", "", operation,
                    serde_json::json!({"reason":if control_envelope {
                        "control_envelope_too_large"
                    } else {
                        "request_envelope_too_large"
                    }}),
                );
            }
            let JSONRPCRequest { id, method, params, trace } = request;
            drop((method, params, trace));
            self.reject_raw_envelope(
                ConnectionRequestId { connection_id, request_id: id },
                invalid_request(if control_envelope {
                    CONTROL_ENVELOPE_TOO_LARGE
                } else {
                    REQUEST_TOO_LARGE
                }),
            ).await;
            return;
        }
        // Account for the original envelope first. Both decoding paths below
        // still validate the native path and enforce the normal read limits.
        if remote && file_read
            && let Some(serde_json::Value::String(path)) =
                request.params.as_mut().and_then(|params| params.get_mut("path"))
            && let Some(asset) = FsRequestProcessor::remote_asset_path(path)
        {
            *path = asset.to_owned();
        }
        // Observed methods outside the allowlist are recorded as "other", which
        // cannot name an API this server lacks. Retain only a protocol identifier.
        let observed_method = mobile_observation_id.as_ref().and_then(|_| {
            (request_method.len() <= 64
                && request_method.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'_' | b'-')
                }))
                .then(|| request_method.to_owned())
        });
        let needs_compact_rejection = raw_bytes > MAX_RAW_REJECTION_METADATA_BYTES
            && serialized_request_bytes_up_to(
                &(&request.method, &request.id, &request.trace),
                MAX_RAW_REJECTION_METADATA_BYTES,
            ) > MAX_RAW_REJECTION_METADATA_BYTES;
        let (early_decoded, early_observation) = if needs_compact_rejection {
            // The raw envelope is already bounded. Decode without creating a
            // span or cloning the trace carrier: failed requests can retain
            // only the compact rejection ID, even in tracing exporters.
            let observation = mobile_observation_id.as_deref().map(start_raw_request_admission);
            let decoded = if ClientRequest::canonical_method_name(request_method).is_some() {
                // A registered method is small and may be an alias. Keep its
                // original spelling and trace for the accepted request's span.
                deserialize_client_request(JSONRPCRequest {
                    id: request.id.clone(),
                    method: request.method.clone(),
                    params: request.params.take(),
                    trace: None,
                })
            } else {
                Err(unknown_client_request(request_method))
            };
            match decoded {
                Ok(decoded) => (Some(decoded), observation),
                Err(error) => {
                    finish_raw_request_admission(observation, Err(&error), observed_method);
                    let JSONRPCRequest { id, method, params, trace } = request;
                    drop((method, params, trace));
                    self.reject_raw_envelope(
                        ConnectionRequestId { connection_id, request_id: id },
                        error,
                    ).await;
                    return;
                }
            }
        } else {
            (None, None)
        };
        tracing::trace!(target: "codex_app_server_handlers::message_processor",
            ?connection_id,
            request_id = ?request.id,
            rpc.request_key_sha256_v1 = %codex_app_server_transport::rpc_request_key_v1(&request.id),
            rpc.clock_id = codex_protocol::timing::process_clock_domain_id(),
            rpc.operation_id = mobile_observation_id.as_deref().unwrap_or_default(),
            rpc.method_category = ClientRequest::canonical_method_name(request_method).unwrap_or("other"),
            "app-server request: {request_method}"
        );
        let request_id = ConnectionRequestId {
            connection_id,
            request_id: request.id.clone(),
        };
        let request_span =
            crate::app_server_tracing::request_span(&request, transport, connection_id, &session);
        if let Some(operation) = mobile_observation_id.as_deref() {
            request_span.record("rpc.operation_id", operation);
        }
        let request_trace = request.trace.take().map(|trace| W3cTraceContext {
            traceparent: trace.traceparent,
            tracestate: trace.tracestate,
        });
        let mut request_context = RequestContext::new(request_id.clone(), request_span, request_trace);
        request_context.set_mobile_observation_id(mobile_observation_id);
        Self::run_request_with_context(
            Arc::clone(&self.outgoing),
            request_context.clone(),
            async {
                let observation = early_observation.or_else(|| {
                    request_context.mobile_observation_id().map(start_raw_request_admission)
                });
                let decoded = match early_decoded {
                    Some(request) => Ok(request),
                    None => deserialize_client_request(request),
                };
                let result = match decoded {
                    Ok(codex_request) => {
                        // Websocket callers finalize outbound readiness in lib.rs after mirroring
                        // session state into outbound state and sending initialize notifications to
                        // this specific connection. Passing `None` avoids marking the connection
                        // ready too early from inside the shared request handler.
                        self.handle_client_request(
                            request_id.clone(),
                            codex_request,
                            Arc::clone(&session),
                            /*outbound_initialized*/ None,
                            request_context.clone(),
                        )
                        .await
                    }
                    Err(error) => Err(error),
                };
                finish_raw_request_admission(
                    observation,
                    result.as_ref().copied(),
                    observed_method,
                );
                if let Err(error) = result {
                    self.outgoing.queue_error(request_id.clone(), error).await;
                }
            },
        )
        .await;
    }

    async fn reject_raw_envelope(&self, request_id: ConnectionRequestId, error: JSONRPCErrorError) {
        if serialized_request_bytes_up_to(&request_id.request_id, MAX_RAW_REJECTION_METADATA_BYTES)
            > MAX_RAW_REJECTION_METADATA_BYTES
        {
            // As in transport-level rejection, an oversized identity is not
            // safe to echo. Retire the route rather than alter or truncate it.
            self.outgoing.fail_connection_delivery(request_id.connection_id).await;
        } else {
            // The RPC owner fences duplicates and bounds the rejection tasks.
            self.outgoing.send_unregistered_error(request_id, error).await;
        }
    }

    /// Handles a typed request path used by in-process embedders.
    ///
    /// This bypasses JSON request deserialization but keeps identical request
    /// semantics by delegating to `handle_client_request`.
    pub async fn process_client_request(
        self: &Arc<Self>,
        connection_id: ConnectionId,
        request: ClientRequest,
        session: Arc<ConnectionSessionState>,
        outbound_initialized: &AtomicBool,
        parent_trace: Option<codex_protocol::protocol::W3cTraceContext>,
    ) {
        if (request.is_control() || matches!(&request, ClientRequest::Initialize { .. }))
            && serialized_request_bytes_up_to(&(&request, &parent_trace), MAX_CONTROL_REQUEST_BYTES)
                > MAX_CONTROL_REQUEST_BYTES
        {
            self.outgoing
                .send_unregistered_error(
                    ConnectionRequestId {
                        connection_id,
                        request_id: request.id().clone(),
                    },
                    invalid_request(CONTROL_ENVELOPE_TOO_LARGE),
                )
                .await;
            return;
        }
        let request_id = ConnectionRequestId {
            connection_id,
            request_id: request.id().clone(),
        };
        let request_span = crate::app_server_tracing::typed_request_span(
            &request,
            connection_id,
            &session,
            parent_trace.as_ref(),
        );
        let request_context = RequestContext::new(request_id.clone(), request_span, parent_trace);
        tracing::trace!(target: "codex_app_server_handlers::message_processor",
            ?connection_id,
            request_id = ?request_id.request_id,
            "app-server typed request"
        );
        Self::run_request_with_context(
            Arc::clone(&self.outgoing),
            request_context.clone(),
            async {
                // In-process clients do not have the websocket transport loop that performs
                // post-initialize bookkeeping, so they still finalize outbound readiness in
                // the shared request handler.
                let result = self
                    .handle_client_request(
                        request_id.clone(),
                        request,
                        Arc::clone(&session),
                        Some(outbound_initialized),
                        request_context.clone(),
                    )
                    .await;
                if let Err(error) = result {
                    self.outgoing.queue_error(request_id.clone(), error).await;
                }
            },
        )
        .await;
    }
}
