//! Owns reading, writing, closing an established local WebSocket connection.

use std::future::Future;

use axum::extract::ws::Message as AxumWebSocketMessage;
use futures::SinkExt;
use futures::StreamExt;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::time::Duration;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message as TungsteniteWebSocketMessage;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::warn;

use crate::outgoing_message::ConnectionId;
use crate::outgoing_message::QueuedOutgoingMessage;
use super::super::CHANNEL_CAPACITY;
use super::super::ConnectionOrigin;
use super::super::ControlReserveSender;
use super::super::TransportEvent;
use super::super::forward_prepared_rpc;
use super::super::next_connection_id;
use super::super::prepare_incoming_rpc;
use super::super::serialize_outgoing_message;

/// WebSocket clients can briefly lag behind normal turn output bursts while the
/// writer task is healthy, so give them more headroom than internal channels.
// Eight internal-channel bursts; saturation disconnects only the slow client.
const WEBSOCKET_OUTBOUND_CHANNEL_CAPACITY: usize = 8 * CHANNEL_CAPACITY;

const WEBSOCKET_CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

// Bound each sink operation; idle sockets without writes are unaffected.
const WEBSOCKET_WRITE_TIMEOUT: Duration = Duration::from_secs(30);

const MAX_WEBSOCKET_BATCH_MESSAGES: usize = 64;

const WEBSOCKET_BATCH_TARGET_BYTES: usize = 64 * 1024;

const _: () = assert!(WEBSOCKET_OUTBOUND_CHANNEL_CAPACITY > CHANNEL_CAPACITY);

pub(crate) async fn run_websocket_connection<M, SinkError, StreamError>(
    websocket_writer: impl futures::sink::Sink<M, Error = SinkError> + Send + 'static,
    websocket_reader: impl futures::stream::Stream<Item = Result<M, StreamError>> + Send + 'static,
    transport_event_tx: ControlReserveSender<TransportEvent>,
    shutdown_token: CancellationToken,
) where
    M: AppServerWebSocketMessage + Send + 'static,
    SinkError: Send + 'static,
    StreamError: std::fmt::Display + Send + 'static,
{
    let connection_id = next_connection_id();
    let (writer_tx, writer_rx) =
        mpsc::channel::<QueuedOutgoingMessage>(WEBSOCKET_OUTBOUND_CHANNEL_CAPACITY);
    let writer_tx_for_reader = writer_tx.clone();
    let disconnect_token = shutdown_token.child_token();
    let registered = tokio::select! {
        biased;
        _ = disconnect_token.cancelled() => return,
        _ = tokio::time::sleep(Duration::from_secs(30)) => return,
        result = transport_event_tx
        .send_unreserved(TransportEvent::ConnectionOpened {
            connection_id,
            origin: ConnectionOrigin::WebSocket,
            writer: writer_tx,
            disconnect_sender: Some(disconnect_token.clone()),
            replaces: None,
        })
        => result,
    };
    if registered.is_err() {
        return;
    }

    // One ping signal is enough to flush tungstenite's pending automatic pong.
    // A close reply is separate and never waits behind that signal.
    let (ping_flush_tx, ping_flush_rx) = mpsc::channel(1);
    let (close_tx, close_rx) = oneshot::channel();
    let mut outbound_task = AbortOnDropHandle::new(tokio::spawn(run_websocket_outbound_loop(
        websocket_writer,
        writer_rx,
        ping_flush_rx,
        close_rx,
        connection_id,
        disconnect_token.clone(),
    )));
    let mut inbound_task = AbortOnDropHandle::new(tokio::spawn(run_websocket_inbound_loop(
        websocket_reader,
        transport_event_tx.clone(),
        writer_tx_for_reader,
        ping_flush_tx,
        close_tx,
        connection_id,
        disconnect_token.clone(),
    )));

    tokio::select! {
        _ = disconnect_token.cancelled() => {
            outbound_task.abort();
            inbound_task.abort();
            let _ = outbound_task.await;
            let _ = inbound_task.await;
        }
        _ = &mut outbound_task => {
            disconnect_token.cancel();
            inbound_task.abort();
            let _ = inbound_task.await;
        }
        result = &mut inbound_task => {
            // Tungstenite queues the peer's close reply while reading. Let the writer
            // flush it, but never let a stalled peer delay cancellation or shutdown.
            let outbound_finished = if matches!(result, Ok(true)) {
                tokio::select! {
                    _ = disconnect_token.cancelled() => false,
                    result = timeout(WEBSOCKET_CLOSE_TIMEOUT, &mut outbound_task) => result.is_ok(),
                }
            } else {
                false
            };
            disconnect_token.cancel();
            if !outbound_finished {
                outbound_task.abort();
                let _ = outbound_task.await;
            }
        }
    }

    let _ = transport_event_tx
        .send_connection_closed(connection_id, &shutdown_token)
        .await;
}

pub(crate) enum IncomingWebSocketMessage<T> {
    Text(T),
    Binary,
    Ping,
    Pong,
    Close,
}

/// Converts concrete WebSocket message types into the small message surface the
/// app-server transport needs, and constructs the only outbound frames it
/// sends directly.
pub(crate) trait AppServerWebSocketMessage: Sized {
    type Payload: std::ops::Deref<Target = str> + Send + 'static;

    fn text(text: String) -> Self;
    fn incoming(self) -> Option<IncomingWebSocketMessage<Self::Payload>>;
}

impl AppServerWebSocketMessage for AxumWebSocketMessage {
    type Payload = axum::extract::ws::Utf8Bytes;

    fn text(text: String) -> Self {
        Self::Text(text.into())
    }

    fn incoming(self) -> Option<IncomingWebSocketMessage<Self::Payload>> {
        Some(match self {
            Self::Text(text) => IncomingWebSocketMessage::Text(text),
            Self::Binary(_) => IncomingWebSocketMessage::Binary,
            Self::Ping(_) => IncomingWebSocketMessage::Ping,
            Self::Pong(_) => IncomingWebSocketMessage::Pong,
            Self::Close(_) => IncomingWebSocketMessage::Close,
        })
    }
}

impl AppServerWebSocketMessage for TungsteniteWebSocketMessage {
    type Payload = tokio_tungstenite::tungstenite::Utf8Bytes;

    fn text(text: String) -> Self {
        Self::Text(text.into())
    }

    fn incoming(self) -> Option<IncomingWebSocketMessage<Self::Payload>> {
        Some(match self {
            Self::Text(text) => IncomingWebSocketMessage::Text(text),
            Self::Binary(_) => IncomingWebSocketMessage::Binary,
            Self::Ping(_) => IncomingWebSocketMessage::Ping,
            Self::Pong(_) => IncomingWebSocketMessage::Pong,
            Self::Close(_) => IncomingWebSocketMessage::Close,
            Self::Frame(_) => return None,
        })
    }
}

async fn websocket_write_succeeded<E>(
    write: impl Future<Output = Result<(), E>>,
    connection_id: ConnectionId,
    operation: &'static str,
) -> bool {
    match timeout(WEBSOCKET_WRITE_TIMEOUT, write).await {
        Ok(result) => result.is_ok(),
        Err(_) => {
            // A partial or buffered write may already have reached the peer.
            // Retire this writer without acknowledging or retrying the frame.
            warn!(
                target: super::LOG_TARGET, ?connection_id,
                operation, "websocket write deadline expired"
            );
            false
        }
    }
}

async fn run_websocket_outbound_loop<M, SinkError>(
    websocket_writer: impl futures::sink::Sink<M, Error = SinkError> + Send + 'static,
    mut writer_rx: mpsc::Receiver<QueuedOutgoingMessage>,
    mut ping_flush_rx: mpsc::Receiver<()>,
    mut close_rx: oneshot::Receiver<()>,
    connection_id: ConnectionId,
    disconnect_token: CancellationToken,
) where
    M: AppServerWebSocketMessage + Send + 'static,
    SinkError: Send + 'static,
{
    tokio::pin!(websocket_writer);
    'writer: loop {
        let queued_message = tokio::select! {
            biased;
            _ = disconnect_token.cancelled() => break,
            close = &mut close_rx => {
                if close.is_ok() {
                    let _ = timeout(WEBSOCKET_CLOSE_TIMEOUT, websocket_writer.flush()).await;
                }
                break;
            }
            ping = ping_flush_rx.recv() => {
                if ping.is_none()
                    || !websocket_write_succeeded(websocket_writer.flush(), connection_id, "pong flush").await
                {
                    break;
                }
                if disconnect_token.is_cancelled() || !close_rx.is_empty() {
                    continue;
                }
                // Give ready application output a turn before another ping.
                // This is a fixed burst bound, not probabilistic select fairness.
                match writer_rx.try_recv() {
                    Ok(queued_message) => Some(queued_message),
                    Err(mpsc::error::TryRecvError::Empty) => continue,
                    Err(mpsc::error::TryRecvError::Disconnected) => break,
                }
            }
            queued_message = writer_rx.recv() => queued_message,
        };
        let Some(mut queued_message) = queued_message else {
            break;
        };
        let mut batch_bytes = 0;
        let mut write_complete_tx = None;
        let mut delivery_credits = Vec::new();
        for index in 0..MAX_WEBSOCKET_BATCH_MESSAGES {
            let flush_boundary = !queued_message.message.can_batch();
            let encoded = queued_message.encoded_json.take();
            let json = match encoded {
                Some(mut encoded) => {
                    delivery_credits.extend(encoded.delivery_credit.take());
                    if encoded.streamed_len.is_some() {
                        serialize_outgoing_message(queued_message.message)
                    } else {
                        String::from_utf8(encoded.bytes).ok()
                    }
                }
                None => serialize_outgoing_message(queued_message.message),
            };
            if let Some(json) = json {
                batch_bytes += json.len();
                if !websocket_write_succeeded(
                    websocket_writer.feed(M::text(json)),
                    connection_id,
                    "application feed",
                )
                .await
                {
                    break 'writer;
                }
                write_complete_tx = queued_message.write_complete_tx;
            }
            if disconnect_token.is_cancelled() {
                break 'writer;
            }
            // Coalesce only already queued deltas, without a timer. Lifecycle,
            // readiness and error events flush before any later output.
            if flush_boundary
                || write_complete_tx.is_some()
                || batch_bytes >= WEBSOCKET_BATCH_TARGET_BYTES
                || index + 1 == MAX_WEBSOCKET_BATCH_MESSAGES
                || !ping_flush_rx.is_empty()
                || !close_rx.is_empty()
            {
                break;
            }
            match writer_rx.try_recv() {
                Ok(next) => queued_message = next,
                Err(_) => break,
            }
        }
        if batch_bytes == 0 {
            continue;
        }
        if !websocket_write_succeeded(websocket_writer.flush(), connection_id, "application flush")
            .await
        {
            break;
        }
        if let Some(write_complete_tx) = write_complete_tx {
            let _ = write_complete_tx.send(std::time::Instant::now());
        }
    }
}

const WEBSOCKET_INLINE_JSON_BYTES: usize = 64 * 1024;

static WEBSOCKET_JSON_JOBS: Semaphore = Semaphore::const_new(4);

static WEBSOCKET_JSON_BYTES: Semaphore = Semaphore::const_new(super::super::INGRESS_BYTE_BUDGET);

async fn forward_websocket_rpc(
    text: impl std::ops::Deref<Target = str> + Send + 'static,
    transport_event_tx: &ControlReserveSender<TransportEvent>,
    connection_id: ConnectionId,
    disconnect_token: &CancellationToken,
) -> bool {
    if text.len() <= WEBSOCKET_INLINE_JSON_BYTES {
        return forward_prepared_rpc(transport_event_tx, connection_id, prepare_incoming_rpc(&text));
    }
    let Ok(input_bytes) = u32::try_from(text.len()) else {
        return false;
    };
    if text.len() > super::super::INGRESS_BYTE_BUDGET {
        warn!(target: super::LOG_TARGET, ?connection_id, "closing websocket over the shared JSON decode budget");
        return false;
    }
    // Waiting holds this one frame and reads no further, so the client feels
    // the busy moment as backpressure. Input and worker credit stay with the
    // offloaded job even if the client disconnects.
    let input_credit = tokio::select! {
        biased;
        () = disconnect_token.cancelled() => return false,
        credit = WEBSOCKET_JSON_BYTES.acquire_many(input_bytes) => match credit {
            Ok(credit) => credit,
            Err(_) => return false,
        },
    };
    let job_credit = tokio::select! {
        biased;
        () = disconnect_token.cancelled() => return false,
        credit = WEBSOCKET_JSON_JOBS.acquire() => match credit {
            Ok(credit) => credit,
            Err(_) => return false,
        },
    };
    let work = AbortOnDropHandle::new(tokio::task::spawn_blocking(move || {
        let _job_credit = job_credit;
        (prepare_incoming_rpc(&text), input_credit)
    }));
    let (prepared, _input_credit) = tokio::select! {
        biased;
        () = disconnect_token.cancelled() => return false,
        result = work => match result {
            Ok(prepared) => prepared,
            Err(_) => return false,
        },
    };
    forward_prepared_rpc(transport_event_tx, connection_id, prepared)
}

async fn run_websocket_inbound_loop<M, StreamError>(
    websocket_reader: impl futures::stream::Stream<Item = Result<M, StreamError>> + Send + 'static,
    transport_event_tx: ControlReserveSender<TransportEvent>,
    // The writer exits when its channel closes, so keep the channel open
    // until this reader ends.
    _writer_open: mpsc::Sender<QueuedOutgoingMessage>,
    ping_flush_tx: mpsc::Sender<()>,
    close_tx: oneshot::Sender<()>,
    connection_id: ConnectionId,
    disconnect_token: CancellationToken,
) -> bool
where
    M: AppServerWebSocketMessage + Send + 'static,
    StreamError: std::fmt::Display + Send + 'static,
{
    tokio::pin!(websocket_reader);
    loop {
        tokio::select! {
            _ = disconnect_token.cancelled() => {
                break;
            }
            incoming_message = websocket_reader.next() => {
                match incoming_message {
                    Some(Ok(message)) => match message.incoming() {
                        Some(IncomingWebSocketMessage::Text(text)) => {
                            if !forward_websocket_rpc(
                                text,
                                &transport_event_tx,
                                connection_id,
                                &disconnect_token,
                            ).await {
                                break;
                            }
                        }
                        Some(IncomingWebSocketMessage::Ping) => {
                            // Both transports queue an automatic pong while reading.
                            match ping_flush_tx.try_send(()) {
                                Ok(()) | Err(mpsc::error::TrySendError::Full(())) => {}
                                Err(mpsc::error::TrySendError::Closed(())) => break,
                            }
                        }
                        Some(IncomingWebSocketMessage::Pong) => {}
                        Some(IncomingWebSocketMessage::Close) => {
                            return !disconnect_token.is_cancelled() && close_tx.send(()).is_ok();
                        }
                        Some(IncomingWebSocketMessage::Binary) => {
                            warn!(target: super::LOG_TARGET, "dropping unsupported binary websocket message");
                        }
                        None => {}
                    },
                    None => break,
                    Some(Err(err)) => {
                        warn!(target: super::LOG_TARGET, "websocket receive error: {err}");
                        break;
                    }
                }
            }
        }
    }
    false
}
