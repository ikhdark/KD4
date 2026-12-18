use crate::auth::SharedAuthProvider;
use crate::common::ResponseEvent;
use crate::common::ResponseStream;
use crate::common::ResponsesWsRequest;
use crate::endpoint::responses_websocket_probe::ResponsesWebsocketProbeError;
use crate::endpoint::responses_websocket_probe::ResponsesWebsocketProbeFailureStage;
use crate::endpoint::responses_websocket_probe::is_probe_rejection;
use crate::endpoint::responses_websocket_probe::probe_tracking_headers;
use crate::endpoint::responses_websocket_silence::ConnectionEnd;
use crate::endpoint::responses_websocket_silence::LinkProbe;
use crate::endpoint::responses_websocket_silence::SilenceMonitor;
use crate::endpoint::session::SMALL_JSON_REQUEST_BYTES;
use crate::endpoint::session::run_blocking_json;
use crate::endpoint::session::run_small_blocking_json;
use crate::error::ApiError;
use crate::provider::Provider;
use crate::response_event_channel::ResponseEventSender;
use crate::response_event_channel::response_event_channel;
use crate::responses_stream::ResponsesEventError;
use crate::responses_stream::ResponsesEventInterpreter;
use crate::responses_stream::ResponsesStreamMetadata;
use crate::responses_stream::json_headers_to_http_headers;
use crate::telemetry::WebsocketTelemetry;
use bytes::Bytes;
use codex_client::TransportError;
use codex_http_client::{EncodedJsonBody, HttpClientFactory};
use codex_websocket_client::WebSocketConnection;
use codex_websocket_client::WebSocketConnector;
use futures::FutureExt;
use futures::Sink;
use futures::Stream;
use http::HeaderMap;
use http::StatusCode;
use serde::Deserialize;
use serde_json::Value;
use serde_json::map::Map as JsonMap;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::sync::MutexGuard;
use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::Utf8Bytes;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::error::ProtocolError;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tracing::Instrument;
use tracing::Span;
use tracing::debug;
use tracing::error;
use tracing::info;
use tracing::instrument;
use tungstenite::extensions::ExtensionsConfig;
use tungstenite::extensions::compression::deflate::DeflateConfig;
use tungstenite::protocol::WebSocketConfig;
use tungstenite::protocol::frame::Fragment;
use tungstenite::protocol::frame::Frame;
use tungstenite::protocol::frame::coding::Data as OpData;
use url::Url;

struct WsStream {
    retired: Arc<AtomicBool>,
    handshake_metadata_emitted: bool,
    tx_command: mpsc::Sender<WsCommand>,
    last_write_id: Arc<AtomicUsize>,
    rx_message: WsIngressReceiver,
    rx_failure: Option<oneshot::Receiver<WsReceiveFailure>>,
    pending_failure: Option<WsReceiveFailure>,
    response_history: crate::responses_stream::ConnectionResponseHistory,
    pump_task: tokio::task::JoinHandle<()>,
}

/// The ingress channel can end for a local reason without the socket reaching EOF.
#[derive(Debug)]
enum WsReceiveFailure {
    Socket(WsError),
    Local(WsError),
    Eof,
}

const WEBSOCKET_INGRESS_CAPACITY: usize = 1600;
const WEBSOCKET_INGRESS_MAX_QUEUED_BYTES: usize = 64 * 1024 * 1024;
const WEBSOCKET_DISPATCH_ADMISSION_TIMEOUT: Duration = Duration::from_secs(15);
const WEBSOCKET_REQUEST_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const WEBSOCKET_WRITE_ERROR_READ_GRACE: Duration = Duration::from_millis(100);
const WEBSOCKET_EARLY_ERROR_MAX_BYTES: usize = 64 * 1024;
const WEBSOCKET_CONTROL_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const WEBSOCKET_PROBE_WRITE_TIMEOUT: Duration = Duration::from_secs(1);
/// The socket task only has to read local state to answer.
const WEBSOCKET_OBSERVE_TIMEOUT: Duration = Duration::from_secs(1);
const WEBSOCKET_INGRESS_OVERFLOW_MESSAGE: &str =
    "responses websocket ingress queue exceeded its bounded capacity";
/// Request text the socket task compresses in one poll before it yields.
const WEBSOCKET_COMPRESSION_STEP_BYTES: usize = 64 * 1024;

#[derive(Clone)]
struct StagedWsMessage {
    message: Message,
    payload_bytes: usize,
    received_at: Instant,
    write_id: usize,
}

#[derive(Clone)]
struct WsIngressSender {
    tx: mpsc::Sender<StagedWsMessage>,
    queued_bytes: Arc<AtomicUsize>,
    capacity_released: Arc<Notify>,
    max_queued_bytes: usize,
}

struct WsIngressReceiver {
    rx: mpsc::Receiver<StagedWsMessage>,
    queued_bytes: Arc<AtomicUsize>,
    capacity_released: Arc<Notify>,
}

#[derive(Debug, PartialEq, Eq)]
enum WsIngressSendError {
    Full,
    Closed,
}

fn ws_ingress_channel(
    capacity: usize,
    max_queued_bytes: usize,
) -> (WsIngressSender, WsIngressReceiver) {
    let (tx, rx) = mpsc::channel(capacity);
    let queued_bytes = Arc::new(AtomicUsize::new(0));
    let capacity_released = Arc::new(Notify::new());
    (
        WsIngressSender {
            tx,
            queued_bytes: Arc::clone(&queued_bytes),
            capacity_released: Arc::clone(&capacity_released),
            max_queued_bytes,
        },
        WsIngressReceiver {
            rx,
            queued_bytes,
            capacity_released,
        },
    )
}

impl WsIngressSender {
    async fn send(&self, staged: &StagedWsMessage) -> Result<(), WsIngressSendError> {
        let payload_bytes = staged.payload_bytes;
        if payload_bytes > self.max_queued_bytes {
            return Err(WsIngressSendError::Full);
        }
        let permit = self
            .tx
            .reserve()
            .await
            .map_err(|_| WsIngressSendError::Closed)?;
        loop {
            // Register before checking the budget to avoid a lost wakeup.
            let released = self.capacity_released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            if self
                .queued_bytes
                .try_update(Ordering::AcqRel, Ordering::Acquire, |queued| {
                    queued
                        .checked_add(payload_bytes)
                        .filter(|next| *next <= self.max_queued_bytes)
                })
                .is_ok()
            {
                // No await after charging the budget: cancellation cannot leak it.
                permit.send(staged.clone());
                return Ok(());
            }
            tokio::select! {
                _ = self.tx.closed() => return Err(WsIngressSendError::Closed),
                _ = released => {}
            }
        }
    }
}

impl WsIngressReceiver {
    async fn recv(&mut self) -> Option<StagedWsMessage> {
        let staged = self.rx.recv().await?;
        self.queued_bytes
            .fetch_sub(staged.payload_bytes, Ordering::AcqRel);
        self.capacity_released.notify_waiters();
        Some(staged)
    }

    fn try_recv(&mut self) -> Option<StagedWsMessage> {
        let staged = self.rx.try_recv().ok()?;
        self.queued_bytes
            .fetch_sub(staged.payload_bytes, Ordering::AcqRel);
        self.capacity_released.notify_waiters();
        Some(staged)
    }
}

enum WsCommand {
    Send {
        message: Message,
        dispatch_guard: Option<Arc<dyn codex_http_client::RequestDispatchGuard>>,
        receipt: WsSendReceipt,
    },
    /// Ask a quiet connection to prove it is alive.
    Ping(LinkProbe),
    /// Refresh the TCP state behind the probe and prove this task is running.
    Observe(LinkProbe, oneshot::Sender<()>),
}

struct PendingProbePing {
    id: u64,
    /// Still waiting for the sink to accept the message; the sink owns it after that.
    message: Option<Message>,
    /// None after the diagnostic timed out with a Ping still in the sink buffer.
    deadline: Option<Instant>,
}

/// Until the request is handed to the sink, dropping the command proves it was
/// never sent. After the handoff, its outcome can be unknown even if the pump exits.
struct WsSendReceipt {
    tx_result: Option<oneshot::Sender<Result<(), WsSendError>>>,
    dispatch_started: bool,
}

impl WsSendReceipt {
    fn is_closed(&self) -> bool {
        self.tx_result.as_ref().is_none_or(oneshot::Sender::is_closed)
    }

    fn finish(mut self, result: Result<(), WsSendError>) {
        if let Some(tx_result) = self.tx_result.take() {
            let _ = tx_result.send(result);
        }
    }
}

impl Drop for WsSendReceipt {
    fn drop(&mut self) {
        if let Some(tx_result) = self.tx_result.take() {
            let _ = tx_result.send(Err(if self.dispatch_started {
                WsSendError::OutcomeUnknown
            } else {
                WsSendError::NotSent
            }));
        }
    }
}

#[derive(Debug)]
enum WsSendError {
    Admission(String),
    NotSent,
    OutcomeUnknown,
    Socket(WsError),
}

struct PendingWsSend {
    message: Option<Message>,
    /// A large text for a compressed connection and the offset of its next
    /// piece. The socket joins the pieces into the one frame an unsplit send
    /// produces, so each poll compresses a bounded amount and the peer is sent
    /// nothing before the last piece.
    pieces: Option<(Bytes, usize)>,
    dispatch_guard: Option<Arc<dyn codex_http_client::RequestDispatchGuard>>,
    receipt: WsSendReceipt,
}

impl PendingWsSend {
    fn new(
        message: Message,
        compressed: bool,
        dispatch_guard: Option<Arc<dyn codex_http_client::RequestDispatchGuard>>,
        receipt: WsSendReceipt,
    ) -> Self {
        let (message, pieces) = match message {
            Message::Text(text)
                if compressed && text.len() > WEBSOCKET_COMPRESSION_STEP_BYTES =>
            {
                (None, Some((Bytes::from(text), 0)))
            }
            message => (Some(message), None),
        };
        Self { message, pieces, dispatch_guard, receipt }
    }

    fn poll(
        &mut self,
        cx: &mut Context<'_>,
        mut socket: Pin<&mut WebSocketConnection>,
        last_write_id: &AtomicUsize,
    ) -> Poll<Result<(), WsSendError>> {
        if !self.receipt.dispatch_started && self.receipt.is_closed() {
            return Poll::Ready(Err(WsSendError::NotSent));
        }
        // Readiness can yield while draining earlier output. Keep admission until
        // the sink is ready for the piece that can queue this request.
        if self.pieces.is_some() || self.message.is_some() {
            std::task::ready!(socket.as_mut().poll_ready(cx)).map_err(WsSendError::Socket)?;
        }
        // Earlier pieces are local compression. Admission still orders the poll
        // that can queue the request for the peer.
        let dispatching = self.pieces.as_ref().is_none_or(|(text, next)| {
            text.len() - next <= WEBSOCKET_COMPRESSION_STEP_BYTES
        });
        let guard = if dispatching { self.dispatch_guard.take() } else { None };
        let mut write = || {
            if let Some((text, next)) = self.pieces.as_mut() {
                let end = text.len().min(*next + WEBSOCKET_COMPRESSION_STEP_BYTES);
                let last = end == text.len();
                let piece = Frame::message_part(
                    text.slice(*next..end),
                    if *next == 0 { OpData::Text } else { OpData::Continue },
                    if last { Fragment::Final } else { Fragment::More },
                );
                *next = end;
                if last {
                    self.receipt.dispatch_started = true;
                    last_write_id.fetch_add(1, Ordering::AcqRel);
                }
                socket
                    .as_mut()
                    .start_send(Message::Frame(piece))
                    .map_err(WsSendError::Socket)?;
                if !last {
                    // Let reads, control frames and other tasks run between pieces.
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                self.pieces = None;
            }
            if let Some(message) = self.message.take() {
                self.receipt.dispatch_started = true;
                last_write_id.fetch_add(1, Ordering::AcqRel);
                socket
                    .as_mut()
                    .start_send(message)
                    .map_err(WsSendError::Socket)?;
            }
            socket.as_mut().poll_flush(cx).map_err(WsSendError::Socket)
        };
        if let Some(guard) = guard {
            let mut result = Poll::Ready(Err(WsSendError::Admission(
                "dispatch guard did not admit the operation".into(),
            )));
            guard
                .admit(&mut || result = write())
                .map_err(WsSendError::Admission)?;
            result
        } else {
            write()
        }
    }
}

enum WsPumpEvent {
    Write(Result<(), WsSendError>),
    Read(Option<Result<Message, WsError>>),
}

impl WsStream {
    /// `compressed` is whether the handshake negotiated permessage-deflate.
    fn new(inner: WebSocketConnection, compressed: bool) -> Self {
        let retired = Arc::new(AtomicBool::new(false));
        let pump_retired = Arc::clone(&retired);
        let last_write_id = Arc::new(AtomicUsize::new(0));
        let pump_write_id = Arc::clone(&last_write_id);
        let (tx_command, mut rx_command) = mpsc::channel::<WsCommand>(32);
        let (tx_message, rx_message) = ws_ingress_channel(
            WEBSOCKET_INGRESS_CAPACITY,
            WEBSOCKET_INGRESS_MAX_QUEUED_BYTES,
        );
        let (tx_failure, rx_failure) = oneshot::channel();
        let pump_task = tokio::spawn(async move {
            let mut inner = inner;
            let mut tx_failure = Some(tx_failure);
            let mut pending_message = None;
            let mut active_probe: Option<LinkProbe> = None;
            // Monotonic for the socket, so a late Pong cannot answer a new response's probe.
            let mut last_ping_id = 0u64;
            let mut pending_ping: Option<PendingProbePing> = None;
            let mut pong_deadline: Option<Instant> = None;
            let mut pending_write: Option<PendingWsSend> = None;
            let mut read_grace_deadline: Option<Instant> = None;
            loop {
                if read_grace_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    break;
                }
                let control_deadline = pong_deadline
                    .into_iter()
                    .chain(pending_ping.as_ref().and_then(|ping| ping.deadline))
                    .chain(read_grace_deadline)
                    .min();
                tokio::select! {
                    command = rx_command.recv(), if pending_write.is_none() && read_grace_deadline.is_none() => {
                        let Some(command) = command else {
                            break;
                        };
                        let (message, dispatch_guard, receipt) = match command {
                            WsCommand::Send { message, dispatch_guard, receipt } => {
                                (message, dispatch_guard, receipt)
                            }
                            WsCommand::Ping(probe) => {
                                if pending_ping.is_none() && probe.is_active() {
                                    last_ping_id += 1;
                                    let message = probe.start_ping(last_ping_id, &inner);
                                    active_probe = Some(probe);
                                    pending_ping = Some(PendingProbePing {
                                        id: last_ping_id,
                                        message: Some(message),
                                        deadline: Some(Instant::now() + WEBSOCKET_PROBE_WRITE_TIMEOUT),
                                    });
                                } else if probe.is_active() {
                                    // An existing Ping already owns the sink; the
                                    // task still serviced this newer probe command.
                                    probe.request_serviced();
                                }
                                continue;
                            }
                            WsCommand::Observe(probe, observed) => {
                                if probe.is_active() {
                                    probe.observe(&inner);
                                }
                                let _ = observed.send(());
                                continue;
                            }
                        };
                        // A cancelled queued request must never be sent later.
                        if receipt.is_closed() {
                            continue;
                        }
                        if pump_retired.load(Ordering::Acquire) {
                            receipt.finish(Err(WsSendError::NotSent));
                            continue;
                        }
                        // A generation write flushes the sink. End any previous
                        // diagnostic attempt and restore the normal resend limit.
                        pending_ping = None;
                        pong_deadline = None;
                        if active_probe.take().is_some() {
                            inner.set_tcp_resend_limit(None);
                        }
                        pending_write =
                            Some(PendingWsSend::new(message, compressed, dispatch_guard, receipt));
                    }
                    // Pause reads at the ingress bounds, but keep dispatch commands
                    // runnable: a reused connection sends before draining ingress.
                    result = async {
                        match pending_message.as_ref() {
                            Some(message) => tx_message.send(message).await,
                            None => std::future::pending().await,
                        }
                    }, if pending_message.is_some() => {
                        match result {
                            Ok(()) => {
                                if matches!(
                                    pending_message.take(),
                                    Some(StagedWsMessage { message: Message::Close(_), .. })
                                ) {
                                    break;
                                }
                            }
                            Err(WsIngressSendError::Full) => {
                                if let Some(tx_failure) = tx_failure.take() {
                                    let _ = tx_failure.send(WsReceiveFailure::Local(
                                        WsError::Io(std::io::Error::other(
                                            WEBSOCKET_INGRESS_OVERFLOW_MESSAGE,
                                        )),
                                    ));
                                }
                                break;
                            }
                            Err(WsIngressSendError::Closed) => break,
                        }
                    }
                    event = std::future::poll_fn(|cx| {
                        let mut socket = Pin::new(&mut inner);
                        // One task owns the socket: a Pending upload or control
                        // flush must not park the reader behind writable I/O.
                        if let Some(write) = pending_write.as_mut()
                            && let Poll::Ready(result) = write.poll(cx, socket.as_mut(), &pump_write_id)
                        {
                            return Poll::Ready(WsPumpEvent::Write(result));
                        }
                        if let Some(ping) = pending_ping.as_mut()
                            && ping.message.is_some()
                            && let Poll::Ready(ready) = socket.as_mut().poll_ready(cx)
                            && let Some(message) = ping.message.take()
                        {
                            let result = ready.and_then(|()| socket.as_mut().start_send(message));
                            if result.is_err() {
                                if let Some(probe) = &active_probe {
                                    probe.ping_finished(ping.id, false);
                                }
                                pending_ping = None;
                            }
                        }
                        if pending_write.is_none()
                            && (pong_deadline.is_some()
                                || pending_ping.as_ref().is_some_and(|ping| ping.message.is_none()))
                            && let Poll::Ready(result) = socket.as_mut().poll_flush(cx)
                        {
                            if let Some(ping) = pending_ping.take() {
                                if ping.message.is_some() {
                                    // This flush serviced a Pong but did not queue our Ping.
                                    pending_ping = Some(ping);
                                    cx.waker().wake_by_ref();
                                } else if ping.deadline.is_some()
                                    && let Some(probe) = &active_probe
                                {
                                    probe.ping_finished(ping.id, result.is_ok());
                                }
                            }
                            if pong_deadline.take().is_some() && let Err(error) = result {
                                return Poll::Ready(WsPumpEvent::Read(Some(Err(error))));
                            }
                        }
                        if pending_message.is_none() {
                            socket.poll_next(cx).map(WsPumpEvent::Read)
                        } else {
                            Poll::Pending
                        }
                    }) => {
                        let message = match event {
                            WsPumpEvent::Write(result) => {
                                let Some(write) = pending_write.take() else {
                                    unreachable!("write event requires an active request write");
                                };
                                if result.is_ok() {
                                    // This flush included any automatically queued Pong.
                                    pong_deadline = None;
                                }
                                if let Err(WsSendError::Socket(error)) = &result {
                                    pump_retired.store(true, Ordering::Release);
                                    if !write.receipt.dispatch_started
                                        || matches!(error, WsError::Protocol(ProtocolError::SendAfterClosing))
                                    {
                                        write.receipt.finish(Err(WsSendError::NotSent));
                                        break;
                                    }
                                    pong_deadline = None;
                                    // A failed upload cannot reuse this socket. Give the
                                    // existing reader a brief chance to stage a rejection.
                                    read_grace_deadline = Some(Instant::now() + WEBSOCKET_WRITE_ERROR_READ_GRACE);
                                }
                                write.receipt.finish(result);
                                continue;
                            }
                            WsPumpEvent::Read(Some(message)) => message,
                            WsPumpEvent::Read(None) => {
                                pump_retired.store(true, Ordering::Release);
                                if let Some(tx_failure) = tx_failure.take() {
                                    let _ = tx_failure.send(WsReceiveFailure::Eof);
                                }
                                break;
                            }
                        };
                        match message {
                            Ok(Message::Ping(_)) => {
                                // Tungstenite has already queued the mandatory reply.
                                if read_grace_deadline.is_none() {
                                    pong_deadline.get_or_insert_with(|| Instant::now() + WEBSOCKET_CONTROL_WRITE_TIMEOUT);
                                }
                            }
                            Ok(Message::Pong(payload)) => {
                                if let Some(probe) = &active_probe && probe.is_active() {
                                    probe.pong(&payload, &inner);
                                }
                            }
                            Ok(message @ (Message::Text(_)
                            | Message::Binary(_)
                            | Message::Close(_)
                            | Message::Frame(_))) => {
                                // Publish Close before staging it: ingress backpressure
                                // must not leave a closed socket eligible for dispatch.
                                if matches!(&message, Message::Close(_)) {
                                    pump_retired.store(true, Ordering::Release);
                                    // No further write is possible. Before start_send the
                                    // request is known unsent; after it, wake recovery to drain
                                    // the already-ordered ingress.
                                    pending_write.take();
                                }
                                pending_message = Some(StagedWsMessage {
                                    payload_bytes: message.len(),
                                    message,
                                    received_at: Instant::now(),
                                    write_id: pump_write_id.load(Ordering::Acquire),
                                });
                            }
                            Err(err) => {
                                if let Some(tx_failure) = tx_failure.take() {
                                    let _ = tx_failure.send(WsReceiveFailure::Socket(err));
                                }
                                break;
                            }
                        }
                    }
                    () = async {
                        if let Some(deadline) = control_deadline {
                            tokio::time::sleep_until(deadline).await;
                        }
                    }, if control_deadline.is_some() => {
                        let now = Instant::now();
                        if pong_deadline.is_some_and(|deadline| now >= deadline) {
                            if let Some(tx_failure) = tx_failure.take() {
                                let _ = tx_failure.send(WsReceiveFailure::Local(
                                    WsError::Io(std::io::Error::new(
                                        std::io::ErrorKind::TimedOut,
                                        "websocket pong write timed out",
                                    )),
                                ));
                            }
                            break;
                        }
                        if let Some(ping) = pending_ping.as_mut()
                            && ping.deadline.is_some_and(|deadline| now >= deadline)
                        {
                            if let Some(probe) = &active_probe {
                                probe.ping_finished(ping.id, false);
                            }
                            if ping.message.is_some() {
                                pending_ping = None;
                            } else {
                                // An already queued frame cannot be removed. Keep
                                // flushing it without blocking reads or queuing
                                // another diagnostic Ping behind it.
                                ping.deadline = None;
                            }
                        }
                    }
                }
            }
            pump_retired.store(true, Ordering::Release);
        });

        Self {
            retired,
            handshake_metadata_emitted: false,
            tx_command,
            last_write_id,
            rx_message,
            rx_failure: Some(rx_failure),
            pending_failure: None,
            response_history: Default::default(),
            pump_task,
        }
    }

    async fn send(&mut self, message: Message, idle_timeout: Duration) -> Result<(), ApiError> {
        let dispatch_guard = codex_http_client::bind_dispatch_guard(None);
        let admission_timeout = idle_timeout.min(WEBSOCKET_DISPATCH_ADMISSION_TIMEOUT);
        let write_timeout = idle_timeout.min(WEBSOCKET_REQUEST_WRITE_TIMEOUT);
        // Reserve before transferring the non-idempotent command. Failure here
        // proves no dispatch; after transfer, even a lost acknowledgement is unknown.
        let permit = tokio::time::timeout(admission_timeout, self.tx_command.reserve())
            .await
            .map_err(|_| ApiError::Retryable {
                message: "timeout waiting for websocket send queue before dispatch".into(),
                delay: None,
            })?
            .map_err(|_| websocket_closed_before_dispatch())?;
        let prior_write_id = self.last_write_id.load(Ordering::Acquire);
        let write_deadline = Instant::now() + write_timeout;
        let (tx_result, rx_result) = oneshot::channel();
        permit.send(WsCommand::Send {
            message,
            dispatch_guard,
            receipt: WsSendReceipt { tx_result: Some(tx_result), dispatch_started: false },
        });
        let reason = match tokio::time::timeout_at(write_deadline, rx_result).await {
            Ok(Ok(Ok(()))) => return Ok(()),
            Ok(Ok(Err(WsSendError::NotSent))) => {
                return Err(websocket_closed_before_dispatch());
            }
            Ok(Ok(Err(WsSendError::Admission(error)))) => return Err(ApiError::Transport(TransportError::Build(error))),
            Ok(Ok(Err(WsSendError::Socket(error)))) => format!("failed to send websocket request: {error}"),
            Ok(Ok(Err(WsSendError::OutcomeUnknown))) => "websocket write was interrupted".into(),
            Ok(Err(_)) => "websocket send acknowledgement was lost".into(),
            Err(_) => format!(
                "websocket request write timed out after {}ms",
                write_timeout.as_millis(),
            ),
        };
        let recover_until = write_deadline.min(Instant::now() + WEBSOCKET_WRITE_ERROR_READ_GRACE);
        if let Some(rejection) = self.early_rejection(prior_write_id, recover_until).await {
            return Err(rejection);
        }
        Err(ApiError::ProviderFailure {
            code: Some("dispatch_outcome_unknown".into()),
            message: format!(
                "Model request outcome is unknown after dispatch ({reason}); automatic replay was stopped to avoid duplicate generation."
            ),
        })
    }

    async fn early_rejection(
        &mut self,
        prior_write_id: usize,
        deadline: Instant,
    ) -> Option<ApiError> {
        // Examine at most the first queued application frame. If it shows
        // progress, belongs to an earlier send, or is unrecognized, a later
        // rejection does not prove this dispatch was never accepted.
        let staged = if let Some(staged) = self.rx_message.try_recv() {
            staged
        } else {
            if Instant::now() >= deadline {
                return None;
            }
            tokio::time::timeout_at(deadline, self.next()).await.ok()??.ok()?
        };
        classify_early_rejection(staged, prior_write_id)
    }

    /// Never waits: a full queue already shows that the socket task is not draining it.
    fn request_ping(&self, probe: &LinkProbe) {
        probe.requested();
        let _ = self.tx_command.try_send(WsCommand::Ping(probe.clone()));
    }

    /// Queue a diagnostic snapshot without borrowing the response reader while it runs. The
    /// receiver resolves once it was taken, or at once if it cannot be queued.
    fn request_link_observation(&self, probe: &LinkProbe) -> oneshot::Receiver<()> {
        let (tx_observed, rx_observed) = oneshot::channel();
        probe.requested();
        let _ = self.tx_command.try_send(WsCommand::Observe(probe.clone(), tx_observed));
        rx_observed
    }

    async fn next(&mut self) -> Option<Result<StagedWsMessage, WsReceiveFailure>> {
        loop {
            if let Some(error) = self.pending_failure.take() {
                if let Some(message) = self.rx_message.try_recv() {
                    self.pending_failure = Some(error);
                    return Some(Ok(message));
                }
                return Some(Err(error));
            }

            if let Some(rx_failure) = self.rx_failure.as_mut() {
                tokio::select! {
                    biased;
                    failure = rx_failure => {
                        self.rx_failure = None;
                        if let Ok(error) = failure {
                            self.pending_failure = Some(error);
                            continue;
                        }
                    }
                    message = self.rx_message.recv() => return message.map(Ok),
                }
            } else {
                return self.rx_message.recv().await.map(Ok);
            }
        }
    }

    fn is_closed(&self) -> bool {
        self.retired.load(Ordering::Acquire)
            || self.pending_failure.is_some()
            || self.pump_task.is_finished()
            || self.response_history.must_retire()
    }
}

impl Drop for WsStream {
    fn drop(&mut self) {
        self.pump_task.abort();
    }
}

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

const WEBSOCKET_CONNECTION_LIMIT_REACHED_CODE: &str = "websocket_connection_limit_reached";
const WEBSOCKET_CONNECTION_LIMIT_REACHED_MESSAGE: &str = "Responses websocket connection limit reached (60 minutes). Create a new websocket connection to continue.";
const PREVIOUS_RESPONSE_NOT_FOUND_CODE: &str = "previous_response_not_found";
const PREVIOUS_RESPONSE_NOT_FOUND_MESSAGE: &str =
    "Previous response was not found. Retrying the full request.";

pub struct ResponsesWebsocketConnection {
    dispatch_auth: Option<SharedAuthProvider>,
    pump_handle: tokio::task::AbortHandle,
    retired: Arc<AtomicBool>,
    stream: Arc<Mutex<Option<WsStream>>>,
    // TODO (pakrym): is this the right place for timeout?
    idle_timeout: Duration,
    metadata: ResponsesStreamMetadata,
    telemetry: Option<Arc<dyn WebsocketTelemetry>>,
}

impl std::fmt::Debug for ResponsesWebsocketConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResponsesWebsocketConnection")
            .field("stream", &"<ws-stream>")
            .field("idle_timeout", &self.idle_timeout)
            .field("metadata", &self.metadata)
            .field("telemetry", &self.telemetry.as_ref().map(|_| "<telemetry>"))
            .finish()
    }
}

impl ResponsesWebsocketConnection {
    fn new(
        stream: WsStream,
        idle_timeout: Duration,
        metadata: ResponsesStreamMetadata,
        telemetry: Option<Arc<dyn WebsocketTelemetry>>,
    ) -> Self {
        Self {
            pump_handle: stream.pump_task.abort_handle(),
            dispatch_auth: None,
            retired: Arc::clone(&stream.retired),
            stream: Arc::new(Mutex::new(Some(stream))),
            idle_timeout,
            metadata,
            telemetry,
        }
    }

    pub fn logical_transport_id(&self) -> Option<&str> {
        self.telemetry.as_ref()?.logical_transport_id()
    }

    pub fn closure_reason(&self) -> Option<&'static str> {
        if self.retired.load(Ordering::Acquire) {
            Some("stream_retired")
        } else if self.pump_handle.is_finished() {
            Some("pump_finished")
        } else {
            None
        }
    }

    pub async fn is_closed(&self) -> bool {
        self.closure_reason().is_some()
    }

    /// Handoff must exclude an active response that may still retire the socket
    /// when its consumer is dropped. Inspect the existing exclusive owner without
    /// waiting; connection health remains a separate check at reuse time.
    pub fn has_active_response(&self) -> bool {
        self.stream.try_lock().is_err()
    }

    pub async fn stream_request(
        &self,
        request: ResponsesWsRequest,
        connection_reused: bool,
        turn_state: Option<Arc<OnceLock<String>>>,
    ) -> Result<ResponseStream, ApiError> {
        self.stream_request_with_dispatch_ready(
            &request,
            connection_reused,
            turn_state,
            || {},
            |_| {},
            || {},
        )
        .await
    }

    pub async fn stream_request_with_dispatch_ready(
        &self,
        request: &ResponsesWsRequest,
        connection_reused: bool,
        turn_state: Option<Arc<OnceLock<String>>>,
        queue_started: impl FnOnce(),
        dispatch_ready: impl FnOnce(Bytes) + Send + 'static,
        stream_established: impl FnOnce() + Send + 'static,
    ) -> Result<ResponseStream, ApiError> {
        self.stream_request_with_response_idle_timeout(
            request,
            connection_reused,
            turn_state,
            /*response_idle_timeout*/ None,
            queue_started,
            dispatch_ready,
            stream_established,
        )
        .await
    }

    /// Like [`Self::stream_request_with_dispatch_ready`], but bounds silence
    /// while waiting for response progress by `response_idle_timeout` when set.
    /// Queueing and sending keep the connection's idle timeout.
    #[allow(clippy::too_many_arguments)]
    #[instrument(
        name = "responses_websocket.stream_request",
        level = "info",
        skip_all,
        fields(transport = "responses_websocket", api.path = "responses")
    )]
    pub async fn stream_request_with_response_idle_timeout(
        &self,
        request: &ResponsesWsRequest,
        connection_reused: bool,
        turn_state: Option<Arc<OnceLock<String>>>,
        response_idle_timeout: Option<Duration>,
        queue_started: impl FnOnce(),
        dispatch_ready: impl FnOnce(Bytes) + Send + 'static,
        stream_established: impl FnOnce() + Send + 'static,
    ) -> Result<ResponseStream, ApiError> {
        self.stream_request_with_transport_attempt(
            request,
            connection_reused,
            turn_state,
            response_idle_timeout,
            queue_started,
            dispatch_ready,
            stream_established,
            None,
        )
        .await
    }

    /// Per-request observer, invoked only when the selected send future is
    /// polled. Queue readiness and successful send retain their own callbacks.
    #[allow(clippy::too_many_arguments)]
    pub async fn stream_request_with_transport_attempt(
        &self,
        request: &ResponsesWsRequest,
        connection_reused: bool,
        turn_state: Option<Arc<OnceLock<String>>>,
        response_idle_timeout: Option<Duration>,
        queue_started: impl FnOnce(),
        dispatch_ready: impl FnOnce(Bytes) + Send + 'static,
        stream_established: impl FnOnce() + Send + 'static,
        transport_attempt: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Result<ResponseStream, ApiError> {
        self.stream_request_with_observers(
            request,
            connection_reused,
            turn_state,
            response_idle_timeout,
            queue_started,
            dispatch_ready,
            stream_established,
            transport_attempt,
            None,
        )
        .await
    }

    /// Override the connection observer for this physical request only.
    #[allow(clippy::too_many_arguments)]
    pub async fn stream_request_with_observers(
        &self,
        request: &ResponsesWsRequest,
        connection_reused: bool,
        turn_state: Option<Arc<OnceLock<String>>>,
        response_idle_timeout: Option<Duration>,
        queue_started: impl FnOnce(),
        dispatch_ready: impl FnOnce(Bytes) + Send + 'static,
        stream_established: impl FnOnce() + Send + 'static,
        transport_attempt: Option<Arc<dyn Fn() + Send + Sync>>,
        request_telemetry: Option<Arc<dyn WebsocketTelemetry>>,
    ) -> Result<ResponseStream, ApiError> {
        self.stream_request_with_payload_observer(
            request, connection_reused, turn_state, response_idle_timeout, queue_started,
            false, move |bytes, _| dispatch_ready(bytes), stream_established,
            transport_attempt, request_telemetry,
        ).await
    }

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

/// Client for connecting to the Responses WebSocket endpoint for one provider.
pub struct ResponsesWebsocketClient {
    provider: Provider,
    auth: SharedAuthProvider,
}

/// Close frame information captured by a handshake probe.
#[derive(Clone, PartialEq, Eq)]
pub struct ResponsesWebsocketClose {
    /// WebSocket close code returned by the server, absent for an empty close frame.
    pub code: Option<String>,
    /// Human-readable close reason returned by the server.
    pub reason: String,
}

/// Result of a handshake-only Responses WebSocket probe.
#[derive(Clone, PartialEq, Eq)]
pub struct ResponsesWebsocketProbe {
    /// Redacted by callers before displaying or serializing support reports.
    pub url: String,
    /// HTTP status returned by the successful WebSocket upgrade.
    pub status: StatusCode,
    /// Allowlisted tracking headers, never included in Debug output.
    pub headers: HeaderMap,
    /// Whether the server reported reasoning support in the upgrade response.
    pub reasoning_included: bool,
    /// Whether the server returned a model catalog ETag in the upgrade response.
    pub models_etag_present: bool,
    /// Whether the server returned a server-selected model in the upgrade response.
    pub server_model_present: bool,
    /// Whether an explicit provider error envelope arrived after upgrade.
    pub rejection_observed: bool,
    /// Close frame received immediately after upgrade, when one arrives quickly.
    pub immediate_close: Option<ResponsesWebsocketClose>,
}

impl std::fmt::Debug for ResponsesWebsocketClose {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResponsesWebsocketClose")
            .field("code", &self.code)
            .finish_non_exhaustive()
    }
}

impl std::fmt::Debug for ResponsesWebsocketProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResponsesWebsocketProbe")
            .field("status", &self.status)
            .field("reasoning_included", &self.reasoning_included)
            .field("models_etag_present", &self.models_etag_present)
            .field("server_model_present", &self.server_model_present)
            .field("rejection_observed", &self.rejection_observed)
            .field("immediate_close", &self.immediate_close)
            .finish_non_exhaustive()
    }
}

impl ResponsesWebsocketClient {
    /// Creates a Responses WebSocket client for an already-resolved provider and auth source.
    pub fn new(provider: Provider, auth: SharedAuthProvider) -> Self {
        Self { provider, auth }
    }

    pub async fn connect(
        &self,
        http_client_factory: &HttpClientFactory,
        extra_headers: HeaderMap,
        default_headers: HeaderMap,
        turn_state: Option<Arc<OnceLock<String>>>,
        telemetry: Option<Arc<dyn WebsocketTelemetry>>,
    ) -> Result<ResponsesWebsocketConnection, ApiError> {
        self.connect_inner(
            http_client_factory,
            extra_headers,
            default_headers,
            turn_state,
            telemetry,
            /*setup_deadline*/ None,
        )
        .await
    }

    /// Opens the connection using the caller's absolute setup deadline for the dial.
    pub async fn connect_with_deadline(
        &self,
        http_client_factory: &HttpClientFactory,
        extra_headers: HeaderMap,
        default_headers: HeaderMap,
        turn_state: Option<Arc<OnceLock<String>>>,
        telemetry: Option<Arc<dyn WebsocketTelemetry>>,
        deadline: Instant,
    ) -> Result<ResponsesWebsocketConnection, ApiError> {
        self.connect_inner(
            http_client_factory,
            extra_headers,
            default_headers,
            turn_state,
            telemetry,
            Some(deadline),
        )
        .await
    }

    #[instrument(
        name = "responses_websocket.connect",
        level = "info",
        skip_all,
        fields(transport = "responses_websocket", api.path = "responses")
    )]
    async fn connect_inner(
        &self,
        http_client_factory: &HttpClientFactory,
        extra_headers: HeaderMap,
        default_headers: HeaderMap,
        turn_state: Option<Arc<OnceLock<String>>>,
        telemetry: Option<Arc<dyn WebsocketTelemetry>>,
        setup_deadline: Option<Instant>,
    ) -> Result<ResponsesWebsocketConnection, ApiError> {
        let ws_url = self
            .provider
            .websocket_url_for_path("responses")
            .map_err(|err| {
                ApiError::Transport(TransportError::Build(format!(
                    "failed to build websocket URL: {err}"
                )))
            })?;

        let mut headers =
            merge_request_headers(&self.provider.headers, extra_headers, default_headers);
        self.auth
            .try_add_auth_headers(&mut headers)
            .map_err(TransportError::from)?;

        let connected = codex_http_client::with_dispatch_guard(
            self.auth.dispatch_guard(),
            connect_websocket(
                ws_url,
                headers,
                http_client_factory,
                turn_state.clone(),
                setup_deadline,
            ),
        )
        .await
        .map_err(|failure| *failure.error)?;
        let mut connection = ResponsesWebsocketConnection::new(
            connected.stream,
            self.provider.stream_idle_timeout,
            connected.metadata,
            telemetry,
        );
        connection.dispatch_auth = Some(self.auth.clone());
        Ok(connection)
    }

    /// Opens a WebSocket connection long enough to validate the upgrade response.
    ///
    /// The probe uses the same URL construction, headers, authentication, TLS,
    /// and custom-CA path as a real Responses WebSocket connection, but it does
    /// not send a request frame. After the HTTP 101 upgrade succeeds, it waits
    /// briefly for an immediate server close frame so diagnostics can distinguish
    /// a usable connection from a policy rejection that closes right away.
    pub async fn probe_handshake(
        &self,
        http_client_factory: &HttpClientFactory,
        extra_headers: HeaderMap,
        default_headers: HeaderMap,
        immediate_close_timeout: Duration,
    ) -> Result<ResponsesWebsocketProbe, ResponsesWebsocketProbeError> {
        self.probe_handshake_inner(
            http_client_factory,
            extra_headers,
            default_headers,
            immediate_close_timeout,
            /*setup_deadline*/ None,
        )
        .await
    }

    /// Uses the caller's absolute setup deadline for the dial. The caller can still
    /// bound the entire probe, including its post-upgrade observation.
    pub async fn probe_handshake_with_deadline(
        &self,
        http_client_factory: &HttpClientFactory,
        extra_headers: HeaderMap,
        default_headers: HeaderMap,
        immediate_close_timeout: Duration,
        deadline: Instant,
    ) -> Result<ResponsesWebsocketProbe, ResponsesWebsocketProbeError> {
        self.probe_handshake_inner(
            http_client_factory,
            extra_headers,
            default_headers,
            immediate_close_timeout,
            Some(deadline),
        )
        .await
    }

    async fn probe_handshake_inner(
        &self,
        http_client_factory: &HttpClientFactory,
        extra_headers: HeaderMap,
        default_headers: HeaderMap,
        immediate_close_timeout: Duration,
        setup_deadline: Option<Instant>,
    ) -> Result<ResponsesWebsocketProbe, ResponsesWebsocketProbeError> {
        let ws_url = self
            .provider
            .websocket_url_for_path("responses")
            .map_err(|err| {
                ApiError::Transport(TransportError::Build(format!(
                    "failed to build websocket URL: {err}"
                )))
            })?;

        let mut headers =
            merge_request_headers(&self.provider.headers, extra_headers, default_headers);
        self.auth
            .try_add_auth_headers(&mut headers)
            .map_err(TransportError::from)
            .map_err(ApiError::from)?;

        let connected = codex_http_client::with_dispatch_guard(
            self.auth.dispatch_guard(),
            connect_websocket(
                ws_url.clone(),
                headers,
                http_client_factory,
                /*turn_state*/ None,
                setup_deadline,
            ),
        )
        .await?;
        let status = connected.response.status();
        let headers = probe_tracking_headers(connected.response.headers());
        let mut stream = connected.stream;
        let deadline = Instant::now() + immediate_close_timeout;
        let mut rejection_observed = false;
        let immediate_close = loop {
            if Instant::now() >= deadline {
                break None;
            }
            let message = match tokio::time::timeout_at(deadline, stream.next()).await {
                Ok(Some(Ok(message))) => message.message,
                Ok(Some(Err(WsReceiveFailure::Socket(err) | WsReceiveFailure::Local(err)))) => {
                    return Err(ResponsesWebsocketProbeError {
                        error: Box::new(ApiError::Stream(format!(
                            "failed to read websocket probe event: {err}"
                        ))),
                        stage: ResponsesWebsocketProbeFailureStage::Unknown,
                        status: Some(status),
                        rejection_observed,
                        headers: Some(headers.clone()),
                    });
                }
                Ok(Some(Err(WsReceiveFailure::Eof)) | None) | Err(_) => break None,
            };
            rejection_observed |= is_probe_rejection(&message);
            if let Some(close) = immediate_close_from_message(message) {
                break Some(close);
            }
        };

        Ok(ResponsesWebsocketProbe {
            url: ws_url.to_string(),
            status,
            headers,
            reasoning_included: connected.metadata.reasoning_included(),
            models_etag_present: connected.metadata.models_etag_present(),
            server_model_present: connected.metadata.server_model_present(),
            rejection_observed,
            immediate_close,
        })
    }
}

fn immediate_close_from_message(message: Message) -> Option<ResponsesWebsocketClose> {
    let Message::Close(frame) = message else {
        return None;
    };
    Some(
        frame
            .map(close_frame_to_probe)
            .unwrap_or(ResponsesWebsocketClose {
                code: None,
                reason: String::new(),
            }),
    )
}

fn close_frame_to_probe(frame: CloseFrame) -> ResponsesWebsocketClose {
    ResponsesWebsocketClose {
        code: Some(frame.code.to_string()),
        reason: frame.reason.to_string(),
    }
}

fn merge_request_headers(
    provider_headers: &HeaderMap,
    extra_headers: HeaderMap,
    default_headers: HeaderMap,
) -> HeaderMap {
    let mut headers = provider_headers.clone();
    headers.extend(extra_headers);
    for name in default_headers.keys() {
        if !headers.contains_key(name) {
            for value in default_headers.get_all(name) {
                headers.append(name, value.clone());
            }
        }
    }
    headers
}

struct ConnectedWebsocket {
    stream: WsStream,
    response: tokio_tungstenite::tungstenite::handshake::client::Response,
    metadata: ResponsesStreamMetadata,
}

async fn connect_websocket(
    url: Url,
    headers: HeaderMap,
    http_client_factory: &HttpClientFactory,
    turn_state: Option<Arc<OnceLock<String>>>,
    setup_deadline: Option<Instant>,
) -> Result<ConnectedWebsocket, ResponsesWebsocketProbeError> {
    info!("connecting to responses websocket");

    let mut request = url.as_str().into_client_request().map_err(|err| {
        ApiError::Transport(TransportError::Build(format!(
            "failed to build websocket request: {err}"
        )))
    })?;
    request.headers_mut().extend(headers);

    let http_client_factory = http_client_factory.clone();
    let connector =
        tokio::task::spawn_blocking(move || WebSocketConnector::new(&http_client_factory))
            .await
            .map_err(|err| {
                ApiError::Stream(format!("websocket TLS configuration task failed: {err}"))
            })?
            .map_err(|err| {
                ResponsesWebsocketProbeError::before_upgrade(
                    ApiError::Transport(TransportError::Build(format!(
                        "failed to configure websocket TLS: {err}"
                    ))),
                    ResponsesWebsocketProbeFailureStage::Tls,
                )
            })?
            .with_tcp_nodelay();
    let response = match setup_deadline {
        Some(deadline) => {
            connector
                .connect_with_deadline(request, websocket_config(), deadline)
                .await
        }
        None => connector.connect(request, websocket_config()).await,
    };

    let (stream, response) = match response {
        Ok((stream, response)) => {
            info!(
                status = %response.status(),
                "successfully connected to responses websocket"
            );
            (stream, response)
        }
        Err(err) => {
            error!("failed to connect to responses websocket");
            let stage = match &err {
                WsError::Tls(_) => ResponsesWebsocketProbeFailureStage::Tls,
                WsError::Io(error)
                    if error
                        .get_ref()
                        .is_some_and(<dyn std::error::Error + Send + Sync>::is::<rustls::Error>) =>
                {
                    ResponsesWebsocketProbeFailureStage::Tls
                }
                _ => ResponsesWebsocketProbeFailureStage::Unknown,
            };
            // The dialer can finish with the same timeout before the caller's
            // outer timer is polled. Keep that failure in the timeout category.
            let error = if matches!(&err, WsError::Io(error) if error.kind() == std::io::ErrorKind::TimedOut)
                && setup_deadline.is_some_and(|deadline| Instant::now() >= deadline)
            {
                ApiError::Transport(TransportError::ConnectionTimeout)
            } else {
                map_ws_error(err, &url)
            };
            return Err(ResponsesWebsocketProbeError::before_upgrade(error, stage));
        }
    };

    let metadata = ResponsesStreamMetadata::from_headers(response.headers());
    metadata.apply_turn_state(turn_state.as_deref());
    // The handshake already rejected any extension this client did not offer.
    let compressed = response
        .headers()
        .get_all(http::header::SEC_WEBSOCKET_EXTENSIONS)
        .iter()
        .any(|value| value.to_str().is_ok_and(|value| value.contains("permessage-deflate")));
    Ok(ConnectedWebsocket {
        stream: WsStream::new(stream, compressed),
        response,
        metadata,
    })
}

fn websocket_config() -> WebSocketConfig {
    let mut extensions = ExtensionsConfig::default();
    extensions.permessage_deflate = Some(DeflateConfig::default());

    let mut config = WebSocketConfig::default();
    config.extensions = extensions;
    config
}

// Tungstenite returns only the raw bytes read alongside a failed upgrade's
// headers. Don't let a prefix masquerade as a provider/authentication error.
// Preserve bodies that are already complete without attempting further reads.
fn complete_upgrade_rejection_body(
    status: StatusCode,
    headers: &HeaderMap,
    tail: Option<Vec<u8>>,
) -> Option<String> {
    if status.is_informational()
        || matches!(
            status,
            StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT | StatusCode::NOT_MODIFIED
        )
        || headers.contains_key(http::header::TRANSFER_ENCODING)
        || headers
            .get_all(http::header::CONTENT_ENCODING)
            .iter()
            .any(|value| !value.as_bytes().eq_ignore_ascii_case(b"identity"))
    {
        return None;
    }

    let lengths = headers.get_all(http::header::CONTENT_LENGTH);
    let mut lengths = lengths.iter();
    let length = lengths.next()?.to_str().ok()?;
    if lengths.next().is_some()
        || length.is_empty()
        || !length.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }

    let bytes = tail?;
    if length.parse::<usize>().ok()? != bytes.len() {
        return None;
    }
    String::from_utf8(bytes).ok()
}

fn map_ws_error(err: WsError, url: &Url) -> ApiError {
    match err {
        WsError::Http(response) => {
            let status = response.status();
            let headers = response.headers().clone();
            let retry_after = codex_http_client::RetryAfter::from_headers(&headers);
            let body = complete_upgrade_rejection_body(status, &headers, response.into_body());
            if body.is_none() {
                debug!(%status, "WebSocket upgrade rejection has no verified complete UTF-8 body");
            }
            ApiError::Transport(TransportError::Http {
                status,
                url: Some(url.to_string()),
                headers: Some(headers),
                body,
                retry_after,
            })
        }
        WsError::ConnectionClosed | WsError::AlreadyClosed => {
            ApiError::WebsocketConnect("websocket closed during connection establishment".to_string())
        }
        WsError::Tls(error) if codex_http_client::is_permanent_connection_error(&error) => {
            ApiError::Transport(TransportError::Build(format!(
                "permanent websocket TLS configuration failure: {error}"
            )))
        }
        WsError::Url(err) => ApiError::Transport(TransportError::Build(format!(
            "invalid websocket configuration: {err}"
        ))),
        // Lost dispatch authority before any byte was sent. Match the HTTP and
        // WebSocket send paths: a request-build failure, not a transport fault
        // that would demote WebSockets for the session.
        WsError::Io(err)
            if err
                .get_ref()
                .is_some_and(
                    <dyn std::error::Error + Send + Sync>::is::<codex_websocket_client::DispatchRejected>,
                ) =>
        {
            ApiError::Transport(TransportError::Build(err.to_string()))
        }
        WsError::Io(err) if codex_http_client::is_permanent_connection_error(&err) => {
            ApiError::Transport(TransportError::Build(format!(
                "permanent websocket configuration failure: {err}"
            )))
        }
        // This adapter is only called by connector.connect, before a usable
        // socket or response.create exists. Established reads and ambiguous
        // writes have separate adapters and retain their replay budget.
        WsError::Io(err) => ApiError::WebsocketConnect(err.to_string()),
        other => ApiError::WebsocketConnect(other.to_string()),
    }
}

#[derive(Debug, Deserialize)]
struct WrappedWebsocketError {
    code: Option<String>,
    message: Option<String>,
    headers: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct WrappedWebsocketErrorEvent {
    status: Option<u16>,
    #[serde(default)]
    error: Option<WrappedWebsocketError>,
    #[serde(default)]
    headers: Option<JsonMap<String, Value>>,
}

fn classify_early_rejection(staged: StagedWsMessage, prior_write_id: usize) -> Option<ApiError> {
    if staged.write_id == prior_write_id {
        return None;
    }
    let error = match staged.message {
        Message::Text(text) if text.len() <= WEBSOCKET_EARLY_ERROR_MAX_BYTES => {
            let envelope: Value = serde_json::from_str(&text).ok()?;
            if envelope.get("type").and_then(Value::as_str) != Some("error") {
                return None;
            }
            // Without a validated response.created, a response-scoped
            // error might belong to an earlier response on this socket.
            map_wrapped_websocket_error_event(&envelope, &text, staged.received_at, |_| false)?
        }
        Message::Close(frame) => websocket_response_close_error(frame, false),
        _ => return None,
    };
    matches!(error, ApiError::WebsocketRejected { .. }).then_some(error)
}

fn map_wrapped_websocket_error_event(
    envelope: &Value,
    original_payload: &str,
    received_at: Instant,
    admits_response_id: impl FnOnce(&str) -> bool,
) -> Option<ApiError> {
    // A late error can be the first frame dequeued after a new send. Honor
    // explicit response identities before granting any replay classification.
    let mut ids = [
        envelope.get("response_id"),
        envelope.get("response").and_then(|response| response.get("id")),
        envelope.get("error").and_then(|error| error.get("response_id")),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str);
    if let Some(id) = ids.next()
        && (!admits_response_id(id) || ids.any(|other| id != other))
    {
        return Some(ApiError::invalid_response(
            "websocket error belongs to a different response",
        ));
    }
    let WrappedWebsocketErrorEvent { status, error, headers } =
        WrappedWebsocketErrorEvent::deserialize(envelope).ok()?;
    // Nested error headers describe this rejection, not the surrounding frame.
    // Keep top-level headers as a compatibility fallback.
    let mut headers = headers.as_ref().map(json_headers_to_http_headers);
    let mut retry_after = headers
        .as_ref()
        .and_then(|headers| codex_http_client::RetryAfter::from_headers_at(headers, received_at));
    if let Some(nested) = error.as_ref()
        .and_then(|error| error.headers.as_ref())
        .and_then(Value::as_object)
    {
        let nested = json_headers_to_http_headers(nested);
        retry_after = codex_http_client::RetryAfter::from_headers_at(&nested, received_at)
            .or(retry_after);
        headers.get_or_insert_with(HeaderMap::new)
            .extend(nested);
    }

    if let Some(error) = error.as_ref()
        && let Some(code) = error.code.as_deref()
        && let Some(fallback_message) = match code {
            WEBSOCKET_CONNECTION_LIMIT_REACHED_CODE => {
                Some(WEBSOCKET_CONNECTION_LIMIT_REACHED_MESSAGE)
            }
            PREVIOUS_RESPONSE_NOT_FOUND_CODE => Some(PREVIOUS_RESPONSE_NOT_FOUND_MESSAGE),
            _ => None,
        }
    {
        return Some(ApiError::WebsocketRejected {
            reason: if code == PREVIOUS_RESPONSE_NOT_FOUND_CODE {
                codex_protocol::error::WebsocketRecoveryReason::PreviousResponseNotFound
            } else {
                codex_protocol::error::WebsocketRecoveryReason::ConnectionLimitReached
            },
            message: error
                .message
                .clone()
                .unwrap_or_else(|| fallback_message.to_string()),
            delay: retry_after,
        });
    }

    let status = StatusCode::from_u16(status?).ok()?;
    if status.is_success() {
        return None;
    }

    Some(ApiError::Transport(TransportError::Http {
        status,
        url: None,
        headers,
        body: Some(original_payload.to_owned()),
        retry_after,
    }))
}

async fn run_websocket_response_stream(
    ws_stream: &mut WsStream,
    tx_event: ResponseEventSender<ApiError>,
    idle_timeout: Duration,
    telemetry: Option<Arc<dyn WebsocketTelemetry>>,
    metadata: ResponsesStreamMetadata,
    turn_state: Option<Arc<OnceLock<String>>>,
) -> Result<(), ApiError> {
    let history = std::mem::take(&mut ws_stream.response_history);
    let mut interpreter =
        ResponsesEventInterpreter::new(&metadata, turn_state, history);
    let mut progress_deadline = tokio::time::Instant::now() + idle_timeout;
    let mut received_text = false;
    let mut response_accepted = false;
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
                "model progress timeout waiting for websocket".into(),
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
                    return Err(ApiError::Stream(
                        "response event consumer dropped".to_string(),
                    ));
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
                            return Err(ApiError::Stream("response event consumer dropped".into()));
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
            break Err(ApiError::WebsocketStreamInterrupted(format!(
                "idle timeout waiting for websocket after {}ms",
                idle_timeout.as_millis()
            )));
        };
        let dequeued_at = Instant::now();
        let mut raw_ingress_residence = None;
        // Every successful message below replaces this value with its original receipt.
        let mut received_at = dequeued_at;
        let mut socket_ended = false;
        let response = response.map(|result| {
            result.and_then(|result| match result {
                Ok(staged) => {
                    raw_ingress_residence = Some(dequeued_at.duration_since(staged.received_at));
                    received_at = staged.received_at;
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
        // Before the poll telemetry: a `tracing::enabled!` check there can make a filtered
        // subscriber drop the next event on this thread.
        if let Some(silence) = silence.as_mut() {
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
        if let Some(t) = telemetry.as_ref() {
            t.on_ws_event_with_ingress(
                &response,
                dequeued_at.duration_since(poll_start),
                raw_ingress_residence,
            );
        }
        let message = match response {
            Ok(Some(Ok(msg))) => msg,
            Ok(Some(Err(err))) => return Err(websocket_read_error(err, socket_ended)),
            Ok(None) if socket_ended => {
                return Err(ApiError::WebsocketStreamInterrupted(
                    "stream closed before response.completed".into(),
                ));
            }
            Ok(None) => {
                return Err(ApiError::Stream(
                    "stream closed before response.completed".into(),
                ));
            }
            Err(err) => {
                return Err(err);
            }
        };

        match message {
            Message::Text(text) => {
                received_text = true;
                let observe = telemetry.as_ref().map(|t| {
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
                    |envelope, interpreter| {
                        map_wrapped_websocket_error_event(envelope, &text, received_at, |id| {
                            interpreter.admits_error_response_id(id)
                        })
                    },
                    observe,
                    |kind| {
                        if let Some(silence) = silence.as_mut() {
                            silence.retain_frame_type(kind);
                        }
                    },
                ) {
                    Ok(events) => events,
                    Err(ResponsesEventError::Parse(error)) => {
                        debug!(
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
                        if response_accepted =>
                    {
                        // A late or inconsistent rejection cannot prove the
                        // generation was never accepted; don't grant a free replay.
                        return Err(ApiError::invalid_response(format!(
                            "websocket rejected an already accepted response: {reason:?}"
                        )));
                    }
                    Err(ResponsesEventError::Api(error)) => return Err(error),
                };
                let mut completed = false;
                for event in events {
                    if let Some(telemetry) = telemetry.as_ref() {
                        telemetry.on_response_event();
                    }
                    let advances = event.advances_model_response();
                    response_accepted |= advances || matches!(event, ResponseEvent::Created { .. });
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

fn websocket_response_close_error(frame: Option<CloseFrame>, received_text: bool) -> ApiError {
    let mut message = "websocket closed by server before response.completed".to_string();
    let code = frame.as_ref().map(|frame| u16::from(frame.code));
    if let Some(frame) = frame {
        message.push_str(&format!(
            " (code {}, reason: {:?})",
            frame.code,
            frame.reason.as_str()
        ));
    }
    if code == Some(1009) && !received_text {
        return ApiError::WebsocketRejected {
            reason: codex_protocol::error::WebsocketRecoveryReason::MessageTooLarge,
            message,
            delay: None,
        };
    }
    ApiError::WebsocketClosed { code, message }
}

fn websocket_response_task_failed(send_may_have_started: bool) -> ApiError {
    if send_may_have_started {
        ApiError::ProviderFailure {
            code: Some("dispatch_outcome_unknown".into()),
            message: "The websocket response task failed after send began; automatic replay was stopped to avoid duplicate generation.".into(),
        }
    } else {
        ApiError::Transport(TransportError::PreDispatch(
            "the websocket response task failed before send".into(),
        ))
    }
}

/// The pump or tungstenite proved rejection before writing this request.
fn websocket_closed_before_dispatch() -> ApiError {
    ApiError::WebsocketRejected {
        reason: codex_protocol::error::WebsocketRecoveryReason::ConnectionClosedBeforeDispatch,
        message: "websocket closed before the request could be written".into(),
        delay: None,
    }
}

fn websocket_read_error(err: WsError, from_socket: bool) -> ApiError {
    let connection_interrupted = from_socket
        && match &err {
            WsError::ConnectionClosed
            | WsError::Protocol(ProtocolError::ResetWithoutClosingHandshake) => true,
            WsError::Io(error) => {
                matches!(
                    error.kind(),
                    std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::BrokenPipe
                        | std::io::ErrorKind::NotConnected
                        | std::io::ErrorKind::UnexpectedEof
                        | std::io::ErrorKind::TimedOut
                ) || (cfg!(windows) && error.raw_os_error() == Some(10054)) // WSAECONNRESET
            }
            _ => false,
        };
    let message = match err {
        WsError::Protocol(ProtocolError::ResetWithoutClosingHandshake) => {
            "websocket closed before response.completed".to_string()
        }
        WsError::Protocol(_) => return ApiError::invalid_response("invalid websocket protocol frame"),
        WsError::Capacity(_) => return ApiError::invalid_response("websocket frame exceeds capacity"),
        WsError::Utf8(_) => return ApiError::invalid_response("invalid websocket UTF-8 message"),
        err => err.to_string(),
    };
    if connection_interrupted {
        ApiError::WebsocketStreamInterrupted(message)
    } else {
        ApiError::Stream(message)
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
