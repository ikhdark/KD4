//! Harness side of the Noise relay.
//!
//! The rendezvous service routes frames by `stream_id`, but does not authenticate
//! the executor or see JSON-RPC plaintext. We claim a stream, complete hybrid IK
//! against the registry-provided executor key, and then expose the result as a
//! normal `JsonRpcConnection`. Outbound JSON-RPC is framed and split into Noise
//! records; inbound records are reordered before decryption and reassembly.

use futures::FutureExt;
use futures::Sink;
use futures::SinkExt;
use futures::Stream;
use futures::StreamExt;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message;
use tracing::Instrument;
use tracing::debug;
use tracing::info;
use uuid::Uuid;

use crate::ExecServerError;
use crate::connection::CHANNEL_CAPACITY;
use crate::connection::JsonRpcConnection;
use crate::connection::JsonRpcConnectionEvent;
use crate::connection::JsonRpcOutbound;
use crate::connection::RpcDispatchInterest;
use crate::connection::JsonRpcTransport;
use crate::connection::WEBSOCKET_KEEPALIVE_INTERVAL;
use crate::noise_channel::InitiatorHandshake;
use crate::noise_channel::NoiseChannelIdentity;
use crate::noise_channel::NoiseChannelPublicKey;
use crate::noise_channel::noise_channel_prologue;
use crate::noise_relay::message_framing::JSONRPC_PROGRESS_TIMEOUT_REASON;
use crate::noise_relay::message_framing::JsonRpcMessageDecoder;
use crate::noise_relay::message_framing::NOISE_RECORD_PLAINTEXT_LEN;
use crate::noise_relay::message_framing::frame_jsonrpc_message;
use crate::noise_relay::ordered_ciphertext::OrderedCiphertextFrames;
use crate::noise_relay::take_next_sequence;
use crate::relay::RelayFrameBodyKind;
use crate::relay::decode_relay_message_frame;
use crate::relay::encode_relay_message_frame;
use crate::relay_proto::RelayMessageFrame;
use crate::websocket_pong_watchdog::WEBSOCKET_PONG_TIMEOUT;
use crate::websocket_pong_watchdog::WEBSOCKET_PONG_TIMEOUT_REASON;
use crate::websocket_pong_watchdog::WebSocketPongWatchdog;

/// Values that bind one harness websocket to the intended executor registration.
///
/// These fields all come from the same registry response. Keeping them together
/// makes that relationship visible at the call site and avoids mixing up the
/// several string and key arguments used to start the handshake.
pub(crate) struct NoiseHarnessConnectionArgs {
    pub(crate) connection_label: String,
    pub(crate) environment_id: String,
    pub(crate) executor_registration_id: String,
    pub(crate) identity: NoiseChannelIdentity,
    pub(crate) responder_public_key: NoiseChannelPublicKey,
    pub(crate) harness_key_authorization: String,
}

// Reset frames are cleartext relay control and are not authenticated by Noise.
// Preserve the availability signal while replacing attacker-controlled reason
// text before it reaches disconnect diagnostics.
const NOISE_RELAY_RESET_DISCONNECT_REASON: &str = "Noise relay stream reset";
// Give a Pong already queued behind data a bounded chance to reach the reader.
const MAX_FRAMES_DRAINED_AFTER_PONG_DEADLINE: usize = 32;
const NOISE_HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const NOISE_HANDSHAKE_TIMEOUT_REASON: &str = "Noise relay handshake timed out";

/// Adapt one harness rendezvous websocket into an authenticated JSON-RPC connection.
///
/// The returned connection is not usable until the background task completes
/// hybrid IK against the registry-pinned exec-server key. Rendezvous can see
/// stream metadata and ciphertext, but never JSON-RPC plaintext or either
/// endpoint's private key. Failures close the connection rather than falling
/// back to plaintext.
pub(crate) fn noise_harness_connection_from_websocket<T, E>(
    stream: T,
    args: NoiseHarnessConnectionArgs,
) -> JsonRpcConnection
where
    T: Sink<Message, Error = E> + Stream<Item = Result<Message, E>> + Unpin + Send + 'static,
    E: std::fmt::Display + Send + 'static,
{
    let NoiseHarnessConnectionArgs {
        connection_label,
        environment_id,
        executor_registration_id,
        identity,
        responder_public_key,
        harness_key_authorization,
    } = args;
    let stream_id = Uuid::new_v4().to_string();
    let (outgoing_tx, mut outgoing_rx) = mpsc::channel::<JsonRpcOutbound>(CHANNEL_CAPACITY);
    let (incoming_tx, incoming_rx) = mpsc::channel(CHANNEL_CAPACITY);
    let (disconnected_tx, disconnected_rx) = watch::channel(false);
    let stream_span = tracing::debug_span!("noise_relay.stream", noise_side = "harness",);
    debug!(
        environment_id,
        executor_registration_id, stream_id, "Noise harness relay details"
    );

    let drain_requested = tokio_util::sync::CancellationToken::new();
    let drain_websocket = drain_requested.clone();
    let websocket_task = tokio::spawn(async move {
        let mut websocket = stream;

        // Bind the Noise transcript to the exact environment registration and
        // virtual relay stream before emitting any handshake bytes. A captured
        // handshake cannot be spliced onto a different routed connection.
        let prologue =
            noise_channel_prologue(&environment_id, &executor_registration_id, &stream_id);
        let (initiator_handshake, request) = match InitiatorHandshake::start(
            &identity,
            &responder_public_key,
            &prologue,
            harness_key_authorization.as_bytes(),
        ) {
            Ok(handshake) => handshake,
            Err(error) => {
                send_disconnected(
                    &incoming_tx,
                    &disconnected_tx,
                    format!("failed to start Noise relay handshake: {error}"),
                );
                return;
            }
        };

        // Resume claims the stream ID at rendezvous; Handshake carries the
        // opaque first IK message. No JSON-RPC data is sent before the
        // responder proves possession of the pinned static key.
        let resume = RelayMessageFrame::resume(stream_id.clone());
        let handshake = RelayMessageFrame::handshake(stream_id.clone(), request);
        // One setup budget includes both writes and every response/control frame.
        // In particular, unrelated ready frames must not renew the read timeout.
        let handshake_deadline = tokio::time::Instant::now() + NOISE_HANDSHAKE_TIMEOUT;
        for frame in [resume, handshake] {
            if let Err(error) = send_websocket_message(
                &mut websocket,
                Message::Binary(encode_relay_message_frame(&frame).into()),
                handshake_deadline,
            )
            .await
            {
                let reason = if tokio::time::Instant::now() >= handshake_deadline {
                    NOISE_HANDSHAKE_TIMEOUT_REASON.to_string()
                } else {
                    format!("failed to write Noise relay handshake: {error}")
                };
                send_disconnected(&incoming_tx, &disconnected_tx, reason);
                return;
            }
        }

        // During the handshake, ignore unrelated routed streams and control
        // frames, but reject data on our stream. Accepting early data would
        // create a plaintext or unauthenticated application path.
        let mut transport = loop {
            // Check explicitly as well as timing out the await: an always-ready
            // stream of ignored frames must not starve the deadline.
            if tokio::time::Instant::now() >= handshake_deadline {
                send_disconnected(
                    &incoming_tx,
                    &disconnected_tx,
                    NOISE_HANDSHAKE_TIMEOUT_REASON.to_string(),
                );
                return;
            }
            let incoming = match tokio::time::timeout_at(handshake_deadline, websocket.next()).await {
                Ok(incoming) => incoming,
                Err(_) => {
                    send_disconnected(
                        &incoming_tx,
                        &disconnected_tx,
                        NOISE_HANDSHAKE_TIMEOUT_REASON.to_string(),
                    );
                    return;
                }
            };
            let Some(incoming_message) = incoming else {
                send_disconnected(
                    &incoming_tx,
                    &disconnected_tx,
                    "Noise relay websocket ended during handshake".to_string(),
                );
                return;
            };
            let message = match incoming_message {
                Ok(Message::Binary(payload)) => payload,
                Ok(Message::Close(_)) => {
                    send_disconnected(
                        &incoming_tx,
                        &disconnected_tx,
                        "Noise relay websocket received close frame during handshake".to_string(),
                    );
                    return;
                }
                Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_)) => continue,
                Ok(Message::Text(_)) => {
                    send_disconnected(
                        &incoming_tx,
                        &disconnected_tx,
                        "Noise relay transport expects binary protobuf frames".to_string(),
                    );
                    return;
                }
                Err(error) => {
                    send_disconnected(
                        &incoming_tx,
                        &disconnected_tx,
                        format!(
                            "failed to read Noise relay websocket from {connection_label}: {error}"
                        ),
                    );
                    return;
                }
            };
            let frame = match decode_relay_message_frame(message.as_ref()) {
                Ok(frame) => frame,
                Err(error) => {
                    send_disconnected(
                        &incoming_tx,
                        &disconnected_tx,
                        format!("failed to parse Noise relay frame: {error}"),
                    );
                    return;
                }
            };
            if frame.stream_id != stream_id {
                debug!("Noise relay ignored frame for unrelated stream during handshake");
                continue;
            }
            match frame.validate() {
                Ok(RelayFrameBodyKind::Handshake) => {
                    let response = match frame.into_handshake_payload() {
                        Ok(response) => response,
                        Err(error) => {
                            send_disconnected(
                                &incoming_tx,
                                &disconnected_tx,
                                format!("invalid Noise relay handshake response: {error}"),
                            );
                            return;
                        }
                    };
                    match initiator_handshake.finish(&response) {
                        Ok(transport) if tokio::time::Instant::now() < handshake_deadline => {
                            info!(
                                noise_event = "handshake",
                                noise_outcome = "ok",
                                "Noise harness handshake completed"
                            );
                            break transport;
                        }
                        Ok(_) => {
                            send_disconnected(
                                &incoming_tx,
                                &disconnected_tx,
                                NOISE_HANDSHAKE_TIMEOUT_REASON.to_string(),
                            );
                            return;
                        }
                        Err(error) => {
                            send_disconnected(
                                &incoming_tx,
                                &disconnected_tx,
                                format!("Noise relay handshake failed: {error}"),
                            );
                            return;
                        }
                    }
                }
                Ok(RelayFrameBodyKind::Reset) => {
                    send_disconnected(
                        &incoming_tx,
                        &disconnected_tx,
                        NOISE_RELAY_RESET_DISCONNECT_REASON.to_string(),
                    );
                    return;
                }
                Ok(
                    RelayFrameBodyKind::Ack
                    | RelayFrameBodyKind::Resume
                    | RelayFrameBodyKind::Heartbeat,
                ) => {}
                Ok(RelayFrameBodyKind::Data) | Err(_) => {
                    send_disconnected(
                        &incoming_tx,
                        &disconnected_tx,
                        "Noise relay received data before handshake completion".to_string(),
                    );
                    return;
                }
            }
        };

        // Keep socket reads, the single ordered write, and application delivery
        // independently pollable in one owner. Noise state never crosses an await.
        let (sink, reader) = websocket.split();
        let mut sink = Some(sink);
        let mut reader = reader.peekable();
        let mut writing = None;
        let mut ping_in_flight = false;
        let mut pong_during_ping = false;
        let mut next_outbound_seq = 0u32;
        let mut inbound_ciphertexts = OrderedCiphertextFrames::default();
        let mut inbound_decoder = JsonRpcMessageDecoder::default();
        // One reordered ciphertext batch is bounded by OrderedCiphertextFrames.
        // Do not read another batch until this one has reached bounded delivery.
        let mut pending_inbound: std::collections::VecDeque<Vec<u8>> = std::collections::VecDeque::new();
        let mut keepalive = tokio::time::interval_at(
            tokio::time::Instant::now() + WEBSOCKET_KEEPALIVE_INTERVAL,
            WEBSOCKET_KEEPALIVE_INTERVAL,
        );
        keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut pong_watchdog = WebSocketPongWatchdog::new(WEBSOCKET_PONG_TIMEOUT);
        let mut pending_outbound: Option<(Vec<u8>, usize, Option<RpcDispatchInterest>)> = None;
        let mut delivery = std::collections::VecDeque::new();
        let mut delivery_deadline = None;
        let mut frames_drained_after_pong_deadline = 0usize;
        let mut reads_paused_at = None;
        let mut drain_received = false;
        let terminal_event = 'relay: loop {
            if drain_websocket.is_cancelled() {
                drain_received = true;
                break 'relay None;
            }
            if delivery.len() < CHANNEL_CAPACITY {
                if let Err(error) = decode_into_delivery(&mut inbound_decoder, &[], &mut delivery) {
                    break 'relay Some(JsonRpcConnectionEvent::invalid_wire_message(error));
                }
            }
            if !delivery.is_empty() {
                delivery_deadline.get_or_insert_with(|| tokio::time::Instant::now() + WEBSOCKET_PONG_TIMEOUT);
            }
            let can_read = delivery.len() < CHANNEL_CAPACITY && pending_inbound.is_empty();
            let now = tokio::time::Instant::now();
            if delivery_deadline.is_some_and(|deadline| deadline <= now) {
                break 'relay Some(JsonRpcConnectionEvent::Disconnected {
                    reason: Some("application_backpressure".into()),
                });
            }
            // The application-stall clock still runs. The Pong and partial
            // message clocks count only time when we can observe peer progress.
            if can_read {
                if let Some(paused_at) = reads_paused_at.take() {
                    pong_watchdog.exclude_read_pause(paused_at, now);
                    inbound_decoder.exclude_read_pause(paused_at, now);
                    inbound_ciphertexts.exclude_read_pause(paused_at, now);
                }
            } else {
                reads_paused_at.get_or_insert(now);
            }
            let gap_deadline = can_read.then(|| inbound_ciphertexts.gap_deadline()).flatten();
            if gap_deadline.is_some_and(|deadline| deadline <= now) {
                break 'relay Some(JsonRpcConnectionEvent::Disconnected {
                    reason: Some(super::ordered_ciphertext::CIPHERTEXT_GAP_TIMEOUT_REASON.into()),
                });
            }
            let progress_deadline = can_read.then(|| inbound_decoder.progress_deadline()).flatten();
            if progress_deadline.is_some_and(|deadline| deadline <= now) {
                break 'relay Some(JsonRpcConnectionEvent::Disconnected {
                    reason: Some(JSONRPC_PROGRESS_TIMEOUT_REASON.into()),
                });
            }
            let pong_deadline = can_read.then(|| pong_watchdog.deadline()).flatten();
            let pong_expired = pong_deadline.is_some_and(|deadline| deadline <= now);
            if pong_expired && (frames_drained_after_pong_deadline >= MAX_FRAMES_DRAINED_AFTER_PONG_DEADLINE
                || std::pin::Pin::new(&mut reader).peek().now_or_never().is_none()) {
                break 'relay Some(JsonRpcConnectionEvent::Disconnected {
                    reason: Some(WEBSOCKET_PONG_TIMEOUT_REASON.into()),
                });
            }
            // Give due keepalives priority over another data fragment.
            if can_read && sink.is_some() && pong_watchdog.deadline().is_none() && keepalive.tick().now_or_never().is_some() {
                writing = sink.take().map(|sink| Box::pin(write_owned(sink, Message::Ping(Vec::new().into()), true)));
                ping_in_flight = true;
                pong_during_ping = false;
            }
            let next_deadline = [
                gap_deadline,
                delivery_deadline,
                progress_deadline,
                pong_deadline.filter(|_| !pong_expired),
            ]
            .into_iter()
            .flatten()
            .min();
            tokio::select! {
                _ = drain_websocket.cancelled() => {
                    drain_received = true;
                    break 'relay None;
                }
                _ = async {
                    match next_deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => {}
                result = async {
                    match writing.as_mut() {
                        Some(write) => write.await,
                        None => std::future::pending().await,
                    }
                }, if writing.is_some() => {
                    let (returned_sink, result, ping) = result;
                    writing = None;
                    sink = Some(returned_sink);
                    if let Err(reason) = result {
                        drain_received = true;
                        break 'relay Some(JsonRpcConnectionEvent::Disconnected {
                            reason: Some(reason),
                        });
                    }
                    if ping {
                        // The peer's response clock starts only after the Ping flushes.
                        ping_in_flight = false;
                        if !pong_during_ping { pong_watchdog.ping_sent(tokio::time::Instant::now()); }
                        frames_drained_after_pong_deadline = 0;
                    }
                }
                permit = incoming_tx.reserve(), if !delivery.is_empty() => {
                    let Ok(permit) = permit else { break 'relay None; };
                    if let Some(event) = delivery.pop_front() { permit.send(event); }
                    delivery_deadline = (!delivery.is_empty()).then(|| tokio::time::Instant::now() + WEBSOCKET_PONG_TIMEOUT);
                }
                _ = keepalive.tick(), if can_read && sink.is_some() && pong_watchdog.deadline().is_none() => {
                    writing = sink.take().map(|sink| Box::pin(write_owned(sink, Message::Ping(Vec::new().into()), true)));
                ping_in_flight = true;
                pong_during_ping = false;
                }
                message = outgoing_rx.recv(), if pending_outbound.is_none() && !pong_expired => {
                    let Some(message) = message else { break 'relay None; };
                    if message.abandoned() { continue; }
                    let framed = frame_jsonrpc_message(&message.message);
                    if message.abandoned() { continue; }
                    pending_outbound = Some(match framed {
                        Ok(frame) => (frame, 0, message.interest),
                        Err(error) => {
                            break 'relay Some(JsonRpcConnectionEvent::MalformedMessage {
                                parse_error: false,
                                reason: error.to_string(),
                            });
                        }
                    });
                }
                _ = std::future::ready(()), if pending_outbound.is_some() && sink.is_some() && !pong_expired => {
                    // Don't consume a sequence/nonce for a discarded request,
                    // or truncate one already split into records.
                    if pending_outbound.as_ref().is_some_and(|(_, offset, interest)| {
                        *offset == 0 && interest.as_ref().is_some_and(RpcDispatchInterest::abandoned)
                    }) {
                        pending_outbound = None;
                        continue;
                    }
                    let seq = match take_next_sequence(&mut next_outbound_seq) {
                        Ok(seq) => seq,
                        Err(error) => {
                            break 'relay Some(JsonRpcConnectionEvent::MalformedMessage {
                                parse_error: false,
                                reason: error.to_string(),
                            });
                        }
                    };
                    let Some((frame, offset, _)) = pending_outbound.as_mut() else { continue; };
                    let end = (*offset + NOISE_RECORD_PLAINTEXT_LEN).min(frame.len());
                    let encrypted = match transport.encrypt(&frame[*offset..end]) {
                        Ok(encrypted) => encrypted,
                        Err(error) => {
                            break 'relay Some(JsonRpcConnectionEvent::MalformedMessage {
                                parse_error: false,
                                reason: error.to_string(),
                            });
                        }
                    };
                    *offset = end;
                    if end == frame.len() { pending_outbound = None; }
                    let frame = RelayMessageFrame::data(stream_id.clone(), seq, encrypted);
                    let message = Message::Binary(encode_relay_message_frame(&frame).into());
                    writing = sink.take().map(|sink| Box::pin(write_owned(sink, message, false)));
                }
                _ = std::future::ready(()), if delivery.len() < CHANNEL_CAPACITY && !pending_inbound.is_empty() => {
                    let Some(ciphertext) = pending_inbound.pop_front() else { continue; };
                    let plaintext = match transport.decrypt(&ciphertext) {
                        Ok(plaintext) => plaintext,
                        Err(error) => {
                            break 'relay Some(JsonRpcConnectionEvent::MalformedMessage {
                                parse_error: false,
                                reason: format!("Noise relay decryption failed: {error}"),
                            });
                        }
                    };
                    if let Err(error) = decode_into_delivery(&mut inbound_decoder, &plaintext, &mut delivery) {
                        break 'relay Some(JsonRpcConnectionEvent::invalid_wire_message(error));
                    }
                }
                incoming = reader.next(), if can_read => {
                    // The deadline may have elapsed while select was waiting, even
                    // if the socket branch wins over the timer in this poll.
                    if pong_watchdog.deadline().is_some_and(|deadline| deadline <= tokio::time::Instant::now()) {
                        frames_drained_after_pong_deadline += 1;
                    }
                    match incoming {
                        Some(Ok(Message::Binary(payload))) => {
                            let frame = match decode_relay_message_frame(&payload) {
                                Ok(frame) => frame,
                                Err(error) => {
                                    break 'relay Some(JsonRpcConnectionEvent::MalformedMessage {
                                        parse_error: false,
                                        reason: error.to_string(),
                                    });
                                }
                            };
                            if frame.stream_id != stream_id { continue; }
                            match frame.validate() {
                                Ok(RelayFrameBodyKind::Data) => {
                                    match frame.into_data().and_then(|data| inbound_ciphertexts.push(data.seq, data.payload)) {
                                        Ok(ciphertexts) => pending_inbound.extend(ciphertexts),
                                        Err(error) => {
                                            break 'relay Some(JsonRpcConnectionEvent::MalformedMessage {
                                                parse_error: false,
                                                reason: error.to_string(),
                                            });
                                        }
                                    }
                                }
                                Ok(RelayFrameBodyKind::Reset) => {
                                    break 'relay Some(JsonRpcConnectionEvent::Disconnected {
                                        reason: Some(NOISE_RELAY_RESET_DISCONNECT_REASON.into()),
                                    });
                                }
                                Ok(RelayFrameBodyKind::Ack | RelayFrameBodyKind::Resume | RelayFrameBodyKind::Heartbeat) => {}
                                _ => {
                                    break 'relay Some(JsonRpcConnectionEvent::MalformedMessage {
                                        parse_error: false,
                                        reason: "Noise relay received invalid post-handshake frame".into(),
                                    });
                                }
                            }
                        }
                        Some(Ok(Message::Pong(_))) => {
                            if ping_in_flight { pong_during_ping = true; }
                            pong_watchdog.received_pong();
                            frames_drained_after_pong_deadline = 0;
                        }
                        Some(Ok(Message::Ping(_) | Message::Frame(_))) => {}
                        Some(Ok(Message::Text(_))) => {
                            break 'relay Some(JsonRpcConnectionEvent::MalformedMessage {
                                parse_error: false,
                                reason: "Noise relay transport expects binary protobuf frames".into(),
                            });
                        }
                        Some(Ok(Message::Close(_))) | None => {
                            break 'relay None;
                        }
                        Some(Err(error)) => { debug!("Noise relay websocket read failed: {error}"); break 'relay None; }
                    }
                }
            }
        };
        // Stop socket work before draining accepted authenticated messages on
        // every terminal path, not only peer Close/EOF. The watch fences new
        // calls; RpcClient preserves ordered responses for existing calls.
        drop(writing);
        drop(sink);
        drop(reader);
        let _ = disconnected_tx.send(true);
        let deadline = delivery_deadline.unwrap_or_else(|| {
            tokio::time::Instant::now() + WEBSOCKET_PONG_TIMEOUT
        });
        // Neither outbound write failure nor local notification overload
        // invalidates already received records. Decrypt only the contiguous
        // accepted prefix without touching the socket again.
        loop {
            for event in delivery.drain(..) {
                match tokio::time::timeout_at(deadline, incoming_tx.send(event)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(_)) => return,
                    Err(_) => {
                        send_disconnected(&incoming_tx, &disconnected_tx, "application_backpressure".into());
                        return;
                    }
                }
            }
            if !drain_received {
                break;
            }
            let buffered = decode_into_delivery(&mut inbound_decoder, &[], &mut delivery);
            if let Err(error) = buffered {
                debug!(%error, "invalid accepted Noise relay data during drain");
                drain_received = false;
                continue;
            }
            if !delivery.is_empty() {
                continue;
            }
            let Some(ciphertext) = pending_inbound.pop_front() else { break; };
            let result = transport.decrypt(&ciphertext)
                .map_err(|error| ExecServerError::Protocol(format!("Noise relay decryption failed: {error}")))
                .and_then(|plaintext| decode_into_delivery(&mut inbound_decoder, &plaintext, &mut delivery));
            if let Err(error) = result {
                debug!(%error, "invalid accepted Noise relay data during drain");
                drain_received = false;
            }
        }
        if let Some(event) = terminal_event {
            let _ = tokio::time::timeout_at(deadline, incoming_tx.send(event)).await;
        }
    }
    .instrument(stream_span));

    JsonRpcConnection {
        outgoing_tx,
        incoming_rx,
        disconnected_rx,
        task_handles: vec![websocket_task],
        transport: JsonRpcTransport::WithDrain(drain_requested),
    }
}

fn decode_into_delivery(
    decoder: &mut JsonRpcMessageDecoder,
    plaintext: &[u8],
    delivery: &mut std::collections::VecDeque<JsonRpcConnectionEvent>,
) -> Result<(), ExecServerError> {
    decoder.push_with_limit(plaintext, CHANNEL_CAPACITY - delivery.len(), |message| {
        delivery.push_back(JsonRpcConnectionEvent::Message(message));
        Ok(())
    })
}

async fn write_owned<T, E>(
    mut sink: T,
    message: Message,
    ping: bool,
) -> (T, Result<(), String>, bool)
where
    T: Sink<Message, Error = E> + Unpin,
    E: std::fmt::Display,
{
    let result = send_websocket_message(
        &mut sink,
        message,
        tokio::time::Instant::now() + WEBSOCKET_PONG_TIMEOUT,
    )
    .await;
    (sink, result, ping)
}

async fn send_websocket_message<T, E>(
    websocket: &mut T,
    message: Message,
    deadline: tokio::time::Instant,
) -> Result<(), String>
where
    T: Sink<Message, Error = E> + Unpin,
    E: std::fmt::Display,
{
    if tokio::time::Instant::now() >= deadline {
        return Err("websocket write timed out".to_string());
    }
    match tokio::time::timeout_at(deadline, websocket.send(message)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err("websocket write timed out".to_string()),
    }
}

fn send_disconnected(
    incoming_tx: &mpsc::Sender<JsonRpcConnectionEvent>,
    disconnected_tx: &watch::Sender<bool>,
    reason: String,
) {
    let _ = disconnected_tx.send(true);
    let _ = incoming_tx.try_send(JsonRpcConnectionEvent::Disconnected {
        reason: Some(reason),
    });
}

