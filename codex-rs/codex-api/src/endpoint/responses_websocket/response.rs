//! Interpret response frames and monitor progress.

use super::errors::map_wrapped_websocket_error_event;
use super::errors::websocket_read_error;
use super::errors::websocket_response_close_error;
use super::pump::WsReceiveFailure;
use super::pump::WsStream;
use super::silence::ConnectionEnd;
use super::silence::SilenceMonitor;
use crate::error::ApiError;
use crate::error::MODEL_PROGRESS_TIMEOUT;
use crate::error::websocket_idle_timeout;
use crate::response_event_channel::ResponseEventSender;
use crate::response_event_channel::consumer_closed;
use crate::responses::ResponseEvent;
use crate::responses_stream::FrameKind;
use crate::responses_stream::ResponsesEventError;
use crate::responses_stream::ResponsesEventInterpreter;
use crate::responses_stream::ResponsesStreamMetadata;
use crate::telemetry::WebsocketTelemetry;
use codex_protocol::error::STREAM_CLOSED_BEFORE_COMPLETION;
use codex_protocol::openai_models::ModelCatalogHint;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Message;
use tracing::debug;

/// The socket task only has to read local state to answer.
const WEBSOCKET_OBSERVE_TIMEOUT: Duration = Duration::from_secs(1);

pub(super) async fn run_websocket_response_stream(
    ws_stream: &mut WsStream,
    tx_event: ResponseEventSender<ApiError>,
    idle_timeout: Duration,
    telemetry: Option<Arc<dyn WebsocketTelemetry>>,
    metadata: ResponsesStreamMetadata,
    turn_state: Option<Arc<OnceLock<String>>>,
    observe_catalog: impl Fn(ModelCatalogHint) + Send + Sync,
) -> Result<(), ApiError> {
    let history = std::mem::take(&mut ws_stream.response_history);
    let owns_upgrade = turn_state.as_ref().is_some_and(|state| metadata.owns_upgrade(state));
    let mut interpreter = ResponsesEventInterpreter::new(&metadata, history);
    if let Some(telemetry) = &telemetry {
        telemetry.on_response_ingress(interpreter.ingress.clone());
    }
    let mut progress_deadline = tokio::time::Instant::now() + idle_timeout;
    let mut received_text = false;
    let mut response_accepted = false;
    let mut lifecycle_started = false;
    let request_write_id = ws_stream.last_write_id();
    let mut silence = telemetry.as_ref().map(|_| SilenceMonitor::new(idle_timeout));
    let report_silence = |evidence| {
        if let (Some(telemetry), Some(evidence)) = (telemetry.as_ref(), evidence) {
            telemetry.on_response_silence(evidence);
        }
    };
    loop {
        if tokio::time::Instant::now() >= progress_deadline {
            report_silence(silence.as_ref().map(SilenceMonitor::timed_out));
            return Err(ApiError::WebsocketStreamInterrupted(
                MODEL_PROGRESS_TIMEOUT.into(),
            ));
        }
        let poll_start = Instant::now();
        let response = loop {
            let wake_at = silence.as_mut().map_or(progress_deadline, |silence| {
                silence.arm(progress_deadline.min(silence.next_probe_at()))
            });
            // Waking to probe only drops a wait. The read holds no message across an await.
            let polled = tokio::select! {
                biased;
                _ = tx_event.closed() => {
                    report_silence(silence.as_ref().and_then(|silence| silence.response_ended(None)));
                    return Err(consumer_closed());
                }
                polled = tokio::time::timeout_at(wake_at, ws_stream.next()) => polled,
            };
            if let Ok(message) = polled {
                break Ok(message);
            }
            if let Some(silence) = silence.as_mut() {
                silence.timer_fired();
                if Instant::now() < progress_deadline {
                    silence.arm(progress_deadline);
                    let observation = ws_stream.request_link_observation(silence.link());
                    // Keep consuming frames and honoring cancellation and the original
                    // watchdog while the socket task services the optional diagnostic.
                    tokio::select! {
                        biased;
                        _ = tx_event.closed() => {
                            report_silence(silence.response_ended(/*end*/ None));
                            return Err(consumer_closed());
                        }
                        response = tokio::time::timeout_at(progress_deadline, ws_stream.next()) => {
                            if let Ok(message) = response {
                                break Ok(message);
                            }
                            silence.timer_fired();
                        }
                        _ = tokio::time::timeout(WEBSOCKET_OBSERVE_TIMEOUT, observation) => {
                            report_silence(silence.probe_due());
                            ws_stream.request_ping(silence.link());
                            continue;
                        }
                    };
                }
                report_silence(Some(silence.timed_out()));
            }
            break Err(ApiError::WebsocketStreamInterrupted(websocket_idle_timeout(idle_timeout)));
        };
        // The pump keeps reading between leases and while compressing the
        // next request. Earlier ingress cannot settle or reject this write.
        if let Ok(Some(Ok(staged))) = &response
            && staged.write_id != request_write_id
            && let Message::Text(text) = &staged.message
            && !crate::responses_stream::is_connection_sideband(text, staged.write_id == 0)
        {
            debug!(target: super::TRACE_TARGET, "ignoring websocket frame staged before dispatch");
            continue;
        }
        let dequeued_at = Instant::now();
        let mut raw_ingress_residence = None;
        // Every successful message below replaces this value with its original receipt.
        let mut received_at = dequeued_at;
        let mut current_write = false;
        let mut socket_ended = false;
        let response = response.map(|result| {
            result.and_then(|result| match result {
                Ok(staged) => {
                    raw_ingress_residence = Some(dequeued_at.duration_since(staged.received_at));
                    received_at = staged.received_at;
                    current_write = staged.write_id == request_write_id;
                    Some(Ok(staged.message))
                }
                Err(WsReceiveFailure::Socket(error)) => {
                    socket_ended = true;
                    Some(Err(error))
                }
                Err(WsReceiveFailure::Eof) => {
                    socket_ended = true;
                    None
                }
                Err(WsReceiveFailure::Local(error)) => Some(Err(error)),
            })
        });
        let poll_duration = dequeued_at.duration_since(poll_start);
        // Deliver staged sidebands and count them on the connection, but never
        // time this response against data from before its write. Socket errors
        // and closure still terminate the current wait.
        let (response_telemetry, mut response_silence) = match &response {
            Ok(Some(Ok(Message::Text(_) | Message::Binary(_)))) if !current_write => {
                if let Some(t) = telemetry.as_ref() {
                    t.on_ws_connection_event(&response, poll_duration);
                }
                (None, None)
            }
            _ => (telemetry.as_ref(), silence.as_mut()),
        };
        // Settle the silence observation at frame receipt, before poll telemetry.
        if let Some(silence) = response_silence.as_deref_mut() {
            match &response {
                Ok(Some(Ok(Message::Text(_) | Message::Binary(_)))) => {
                    report_silence(silence.frame_received(received_at));
                }
                Ok(Some(Ok(Message::Close(_)))) => {
                    report_silence(silence.response_ended(Some(ConnectionEnd::Closed)));
                }
                Ok(Some(Err(error))) => {
                    report_silence(silence.response_ended(ConnectionEnd::from_error(error)));
                }
                Ok(None) => report_silence(silence.response_ended(/*end*/ None)),
                // A timeout has already been reported.
                Ok(Some(Ok(_))) | Err(_) => {}
            }
        }
        if let Some(t) = response_telemetry {
            t.on_ws_event_with_ingress(&response, poll_duration, raw_ingress_residence);
        }
        let message = match response {
            Ok(Some(Ok(msg))) => msg,
            Ok(Some(Err(err))) => return Err(websocket_read_error(err, socket_ended)),
            Ok(None) if socket_ended => {
                return Err(ApiError::WebsocketStreamInterrupted(
                    STREAM_CLOSED_BEFORE_COMPLETION.into(),
                ));
            }
            Ok(None) => {
                return Err(ApiError::Stream(
                    STREAM_CLOSED_BEFORE_COMPLETION.into(),
                ));
            }
            Err(err) => {
                return Err(err);
            }
        };

        match message {
            Message::Text(text) => {
                received_text = true;
                let observe = response_telemetry.map(|t| {
                    move |observation, created_with_response_id| {
                        if created_with_response_id {
                            t.on_response_created();
                        }
                        t.on_provider_observation(observation);
                    }
                });
                let events = match interpreter.process_payload(
                    &text,
                    received_at,
                    // A pre-write sideband from a startup or cached socket
                    // can carry connection metadata, not this turn's token.
                    turn_state.as_deref().filter(|_| current_write || owns_upgrade),
                    |envelope, interpreter| {
                        map_wrapped_websocket_error_event(envelope, &text, received_at, |id| {
                            interpreter.admits_error_response_id(id)
                        })
                    },
                    observe,
                    &observe_catalog,
                    |kind| {
                        // These can precede the first consumer-visible event.
                        // They fence replay, but do not extend the progress deadline.
                        lifecycle_started |= matches!(
                            kind,
                            Some(FrameKind::Created | FrameKind::Queued | FrameKind::InProgress)
                        );
                        if let Some(silence) = response_silence {
                            silence.retain_frame_type(kind);
                        }
                    },
                ) {
                    Ok(events) => events,
                    Err(ResponsesEventError::Parse(error)) => {
                        debug!(
                            target: super::TRACE_TARGET,
                            payload_bytes = text.len(),
                            category = ?error.classify(),
                            line = error.line(),
                            column = error.column(),
                            "failed to parse websocket event"
                        );
                        return Err(ApiError::invalid_response(
                            crate::responses_stream::decode_diagnostic(
                                &format!(
                                    "failed to parse websocket event ({} payload bytes)",
                                    text.len()
                                ),
                                &error,
                            ),
                        ));
                    }
                    Err(ResponsesEventError::Api(ApiError::WebsocketRejected { reason, .. }))
                        if response_accepted || lifecycle_started =>
                    {
                        // A late or inconsistent rejection cannot prove the
                        // generation was never accepted; don't grant a free replay.
                        return Err(ApiError::invalid_response(format!(
                            "websocket rejected an already accepted response: {reason:?}"
                        )));
                    }
                    Err(ResponsesEventError::Api(ApiError::Transport(
                        codex_http_client::TransportError::Http {
                            status: http::StatusCode::TOO_MANY_REQUESTS,
                            ..
                        },
                    ))) if lifecycle_started && !response_accepted => {
                        // The relay can only fence a 429 after Created or output.
                        // Do not let a status after queued/in_progress look like
                        // a refusal before acceptance when Created was omitted.
                        return Err(ApiError::invalid_response(
                            "websocket returned HTTP 429 after the response started",
                        ));
                    }
                    Err(ResponsesEventError::Api(error)) => return Err(error),
                };
                let mut completed = false;
                for event in events {
                    if let Some(telemetry) = response_telemetry {
                        telemetry.on_response_event();
                    }
                    let advances = event.advances_model_response();
                    response_accepted = response_accepted || event.confirms_request_acceptance();
                    let is_completed = matches!(event, ResponseEvent::Completed { .. });
                    let delivery_start = Instant::now();
                    tx_event.send(Ok(event)).await?;
                    if advances {
                        progress_deadline = tokio::time::Instant::now() + idle_timeout;
                    } else {
                        progress_deadline += delivery_start.elapsed();
                    }
                    completed |= is_completed;
                }
                if interpreter.take_model_progress() {
                    progress_deadline = tokio::time::Instant::now() + idle_timeout;
                }
                if completed {
                    ws_stream.response_history = interpreter.into_connection_history();
                    return Ok(());
                }
            }
            Message::Binary(_) => {
                return Err(ApiError::invalid_response(
                    "unexpected binary websocket event",
                ));
            }
            Message::Close(frame) => {
                return Err(websocket_response_close_error(frame, received_text));
            }
            Message::Frame(_) => {}
            Message::Ping(_) | Message::Pong(_) => {}
        }
    }
}
