//! Serialize and dispatch one request under an exclusive connection lease.

use super::ResponsesWebsocketConnection;
use super::WEBSOCKET_DISPATCH_ADMISSION_TIMEOUT;
use super::errors::websocket_closed_before_dispatch;
use super::errors::websocket_dispatch_outcome_unknown;
use super::pump::WsStream;
use super::response::run_websocket_response_stream;
use crate::endpoint::session::SMALL_JSON_REQUEST_BYTES;
use crate::endpoint::session::run_blocking_json;
use crate::endpoint::session::run_small_blocking_json;
use crate::error::ApiError;
use crate::response_event_channel::response_event_channel;
use crate::responses::ResponseStream;
use crate::responses::ResponsesWsRequest;
use crate::telemetry::WebsocketTelemetry;
use bytes::Bytes;
use codex_client::TransportError;
use codex_http_client::EncodedJsonBody;
use codex_protocol::openai_models::ModelCatalogHint;
use futures::FutureExt;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::MutexGuard;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::Utf8Bytes;
use tracing::Instrument;
use tracing::Span;

/// Retire while still holding exclusive access unless the response completed
/// cleanly or the send was never polled.
struct ResponseConnectionLease<'a> {
    stream: MutexGuard<'a, Option<WsStream>>,
    retired: &'a AtomicBool,
    armed: bool,
}

impl Drop for ResponseConnectionLease<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.retired.store(true, Ordering::Release);
            drop(self.stream.take());
        }
    }
}

impl ResponsesWebsocketConnection {
    /// Override the connection observer for this physical request only.
    #[allow(clippy::too_many_arguments)]
    pub async fn stream_request_with_payload_observer(
        &self,
        request: &ResponsesWsRequest,
        connection_reused: bool,
        turn_state: Option<Arc<OnceLock<String>>>,
        response_idle_timeout: Option<Duration>,
        queue_started: impl FnOnce(),
        capture_digest: bool,
        dispatch_ready: impl FnOnce(Bytes, Option<String>) + Send + 'static,
        stream_established: impl FnOnce() + Send + 'static,
        transport_attempt: Option<Arc<dyn Fn() + Send + Sync>>,
        request_telemetry: Option<Arc<dyn WebsocketTelemetry>>,
    ) -> Result<ResponseStream, ApiError> {
        self.stream_request_with_catalog_observer(
            request, connection_reused, turn_state, response_idle_timeout, queue_started,
            capture_digest, dispatch_ready, stream_established, transport_attempt,
            request_telemetry, |_| {},
        ).await
    }

    /// Catalog metadata belongs to this physical request, not the socket's next user.
    #[allow(clippy::too_many_arguments)]
    pub async fn stream_request_with_catalog_observer(
        &self,
        request: &ResponsesWsRequest,
        connection_reused: bool,
        turn_state: Option<Arc<OnceLock<String>>>,
        response_idle_timeout: Option<Duration>,
        queue_started: impl FnOnce(),
        capture_digest: bool,
        dispatch_ready: impl FnOnce(Bytes, Option<String>) + Send + 'static,
        stream_established: impl FnOnce() + Send + 'static,
        transport_attempt: Option<Arc<dyn Fn() + Send + Sync>>,
        request_telemetry: Option<Arc<dyn WebsocketTelemetry>>,
        observe_catalog: impl Fn(ModelCatalogHint) + Send + Sync + 'static,
    ) -> Result<ResponseStream, ApiError> {
        let (tx_event, rx_event) = response_event_channel::<ApiError>(1600);
        let stream = Arc::clone(&self.stream);
        let dispatch_auth = self.dispatch_auth.clone();
        let dispatch_guard = codex_http_client::bind_dispatch_guard(
            dispatch_auth
                .as_ref()
                .and_then(|auth| auth.dispatch_guard()),
        );
        let retired = Arc::clone(&self.retired);
        let idle_timeout = self.idle_timeout;
        let response_idle_timeout = response_idle_timeout.unwrap_or(idle_timeout);
        let metadata = self.metadata.clone();
        let upstream_request_id = metadata.upstream_request_id().map(str::to_string);
        let telemetry = request_telemetry.or_else(|| self.telemetry.clone());
        // The serialized size is not known without traversing the request (an
        // individual item may carry a large tool result or data URL). Admit the
        // job before taking its owned snapshot; request history is shared.
        // A frame proven small is encoded in the short lane instead of waiting
        // behind bulk jobs. The proof stops at the small bound, so a large
        // request costs at most that much extra work before the bulk job.
        let small = run_small_blocking_json(|| {
            let request = request.clone();
            move || {
                websocket_request_fits(&request, SMALL_JSON_REQUEST_BYTES)
                    .then(|| serialize_websocket_request(&request, capture_digest))
                    .transpose()
            }
        })
        .await?;
        let (request_text, digest) = match small {
            Some(serialized) => serialized,
            None => {
                run_blocking_json(|| {
                    let request = request.clone();
                    move || serialize_websocket_request(&request, capture_digest)
                })
                .await?
            }
        };
        let encoded_request: Bytes = request_text.clone().into();
        let (tx_send_complete, rx_send_complete) = oneshot::channel();
        queue_started();

        let current_span = Span::current();
        tokio::spawn(
            #[expect(
                clippy::await_holding_invalid_type,
                reason = "the guard serializes exclusive use of the websocket stream for the lifetime of the response stream"
            )]
            async move {
                let mut send_polled = false;
                let mut tx_send_complete = Some(tx_send_complete);
                let request_task = async {
                    let mut notify_send_complete = || {
                        if let Some(sender) = tx_send_complete.take() {
                            let _ = sender.send(Ok(()));
                        }
                    };
                    let guard = tokio::select! {
                        biased;
                        _ = tx_event.closed() => return,
                        guard = tokio::time::timeout(idle_timeout.min(WEBSOCKET_DISPATCH_ADMISSION_TIMEOUT), stream.lock()) => {
                            match guard {
                                Ok(guard) => guard,
                                Err(_) => {
                                    // Nothing was sent: do not retire the active connection or
                                    // treat local contention as a dispatched request.
                                    notify_send_complete();
                                    let _ = tx_event.send(Err(ApiError::Transport(
                                        TransportError::PreDispatch(
                                            "timeout waiting for websocket dispatch queue".to_string(),
                                        ),
                                    ))).await;
                                    return;
                                }
                            }
                        },
                    };
                    // Abandon queued work without invalidating an unused connection.
                    if tx_event.is_closed() {
                        return;
                    }
                    // Queue admission may outlive logout/account replacement. Check
                    // after the exclusive socket wait, not when setup was prepared.
                    if let Some(auth) = dispatch_auth
                        && let Err(err) = auth.validate_auth_scope()
                    {
                        notify_send_complete();
                        let _ = tx_event
                            .send(Err(ApiError::Transport(TransportError::from(err))))
                            .await;
                        return;
                    }
                    if guard.is_none() {
                        notify_send_complete();
                        let _ = tx_event
                            .send(Err(websocket_closed_before_dispatch()))
                            .await;
                        return;
                    }

                    // This callback still cannot have dispatched a message.
                    dispatch_ready(encoded_request, digest);
                    let mut lease = ResponseConnectionLease {
                        stream: guard,
                        retired: &retired,
                        armed: true,
                    };
                    let Some(ws_stream) = lease.stream.as_mut() else {
                        unreachable!("admitted websocket stream");
                    };
                    let result = 'response: {
                        let send_result = tokio::select! {
                            biased;
                            _ = tx_event.closed() => None,
                            result = async {
                                send_polled = true;
                                codex_http_client::with_dispatch_guard(dispatch_guard, async {
                                    codex_http_client::admit_dispatch(send_websocket_request(
                                        ws_stream,
                                        request_text,
                                        idle_timeout,
                                        telemetry.as_ref(),
                                        connection_reused,
                                        transport_attempt.as_deref(),
                                    )).await.map_err(|error| ApiError::Transport(TransportError::Build(error)))?
                                }).await
                            } => Some(result),
                        };
                        let Some(send_result) = send_result else {
                            if !send_polled {
                                lease.armed = false;
                                return;
                            }
                            break 'response Err(ApiError::Stream(
                                "response event consumer dropped".to_string(),
                            ));
                        };
                        if send_result.is_ok() {
                            stream_established();
                        }
                        notify_send_complete();
                        if let Err(err) = send_result {
                            break 'response Err(err);
                        }
                        let initial_events = if ws_stream.handshake_metadata_emitted {
                            metadata.reused_websocket_initial_events()
                        } else {
                            ws_stream.handshake_metadata_emitted = true;
                            if let Some(hint) = metadata.catalog_hint.clone() {
                                observe_catalog(hint);
                            }
                            metadata.initial_events()
                        };
                        for event in initial_events {
                            if tx_event.send(Ok(event)).await.is_err() {
                                break 'response Err(ApiError::Stream(
                                    "response event consumer dropped".to_string(),
                                ));
                            }
                        }

                        run_websocket_response_stream(
                            ws_stream,
                            tx_event.clone(),
                            response_idle_timeout,
                            telemetry,
                            metadata,
                            turn_state,
                            observe_catalog,
                        )
                        .await
                    };

                    if let Err(err) = result {
                        // Abort without waiting for a graceful close or holding
                        // the connection lock across the terminal event send.
                        drop(lease);
                        let _ = tx_event.send(Err(err)).await;
                    } else if !lease.stream.as_ref().is_some_and(WsStream::is_closed) {
                        lease.armed = false;
                    }
                };
                // The lease has already retired an in-flight socket on unwind.
                // Surface observer failure even if the caller already received its stream.
                if AssertUnwindSafe(request_task).catch_unwind().await.is_err() {
                    let error = websocket_response_task_failed(send_polled);
                    if let Some(sender) = tx_send_complete.take() {
                        let _ = sender.send(Err(error));
                    } else {
                        let _ = tx_event.send(Err(error)).await;
                    }
                }
            }
            .instrument(current_span),
        );
        rx_send_complete
            .await
            .map_err(|_| websocket_response_task_failed(/*send_may_have_started*/ true))??;

        Ok(ResponseStream {
            rx_event,
            upstream_request_id,
        })
    }
}

fn websocket_response_task_failed(send_may_have_started: bool) -> ApiError {
    if send_may_have_started {
        websocket_dispatch_outcome_unknown("The websocket response task failed after send began")
    } else {
        ApiError::Transport(TransportError::PreDispatch(
            "the websocket response task failed before send".into(),
        ))
    }
}

async fn send_websocket_request(
    ws_stream: &mut WsStream,
    request_text: Utf8Bytes,
    idle_timeout: Duration,
    telemetry: Option<&Arc<dyn WebsocketTelemetry>>,
    connection_reused: bool,
    transport_attempt: Option<&(dyn Fn() + Send + Sync)>,
) -> Result<(), ApiError> {
    let request_start = Instant::now();
    if let Some(observer) = transport_attempt {
        observer();
    }
    let result = ws_stream
        .send(Message::Text(request_text), idle_timeout)
        .await;

    if let Some(t) = telemetry.as_ref() {
        t.on_ws_request(
            request_start.elapsed(),
            result.as_ref().err(),
            connection_reused,
        );
    }

    result?;

    Ok(())
}

/// Whether the request encodes to at most `limit` bytes. Encoding stops at the
/// first write past the limit, which bounds the bytes produced but not the
/// bytes scanned: one long escape-free string is scanned whole before that
/// write. An encoding error also reports `false`, leaving the bulk path to
/// produce the request or its error.
fn websocket_request_fits(request: &ResponsesWsRequest, limit: usize) -> bool {
    struct Budget(usize);

    impl std::io::Write for Budget {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_sub(bytes.len())
                .ok_or(std::io::ErrorKind::Other)?;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    serde_json::to_writer(Budget(limit), request).is_ok()
}

fn serialize_websocket_request(
    request: &ResponsesWsRequest,
    capture_digest: bool,
) -> Result<(Utf8Bytes, Option<String>), ApiError> {
    let encode_error = |err| ApiError::Stream(format!("failed to encode websocket request: {err}"));
    if capture_digest {
        let (body, digest) = EncodedJsonBody::encode_with_sha256(request).map_err(encode_error)?;
        let text = Utf8Bytes::try_from(body.shared_bytes())
            .map_err(|err| ApiError::Stream(format!("failed to encode websocket request: {err}")))?;
        Ok((text, Some(digest)))
    } else {
        serde_json::to_string(request)
            .map(|text| (Utf8Bytes::from(text), None))
            .map_err(encode_error)
    }
}
