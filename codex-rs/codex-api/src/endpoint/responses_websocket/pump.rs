//! Single socket owner: bounded ingress, guarded writes and control frames.

mod ingress;
mod pending_send;

use super::WEBSOCKET_DISPATCH_ADMISSION_TIMEOUT;
use super::errors::map_wrapped_websocket_error_event;
use super::errors::websocket_closed_before_dispatch;
use super::errors::socket_error_loses_connection;
use super::errors::websocket_response_close_error;
use super::silence::LinkProbe;
use crate::error::ApiError;
use codex_http_client::TransportError;
use codex_websocket_client::WebSocketConnection;
use futures::FutureExt;
use futures::Sink;
use futures::Stream;
use serde_json::Value;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::task::Poll;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::error::ProtocolError;
pub(super) use ingress::StagedWsMessage;
use ingress::WsIngressReceiver;
use ingress::WsIngressSendError;
use ingress::ws_ingress_channel;
use pending_send::PendingWsSend;
use pending_send::WsSendError;
use pending_send::WsSendReceipt;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

pub(super) struct WsStream {
    pub(super) retired: Arc<AtomicBool>,
    pub(super) handshake_metadata_emitted: bool,
    tx_command: mpsc::Sender<WsCommand>,
    last_write_id: Arc<AtomicUsize>,
    rx_message: WsIngressReceiver,
    rx_failure: Option<oneshot::Receiver<WsReceiveFailure>>,
    pending_failure: Option<WsReceiveFailure>,
    pub(super) response_history: crate::responses_stream::ConnectionResponseHistory,
    pub(super) pump_task: tokio::task::JoinHandle<()>,
}

/// The ingress channel can end for a local reason without the socket reaching EOF.
#[derive(Debug)]
pub(super) enum WsReceiveFailure {
    Socket(WsError),
    Local(WsError),
    Eof,
}

const WEBSOCKET_INGRESS_CAPACITY: usize = 1600;
const WEBSOCKET_INGRESS_MAX_QUEUED_BYTES: usize = 64 * 1024 * 1024;
const WEBSOCKET_REQUEST_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const WEBSOCKET_WRITE_ERROR_READ_GRACE: Duration = Duration::from_millis(100);
const WEBSOCKET_EARLY_ERROR_MAX_BYTES: usize = 64 * 1024;
const WEBSOCKET_CONTROL_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const WEBSOCKET_PROBE_WRITE_TIMEOUT: Duration = Duration::from_secs(1);
const WEBSOCKET_INGRESS_OVERFLOW_MESSAGE: &str =
    "responses websocket ingress queue exceeded its bounded capacity";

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

enum WsPumpEvent {
    Write(Result<(), WsSendError>),
    Read(Option<Result<Message, WsError>>),
}

impl WsStream {
    /// `compressed` is whether the handshake negotiated permessage-deflate.
    pub(super) fn new(inner: WebSocketConnection, compressed: bool) -> Self {
        let retired = Arc::new(AtomicBool::new(false));
        let pump_retired = Arc::clone(&retired);
        let last_write_id = Arc::new(AtomicUsize::new(0));
        let pump_write_id = Arc::clone(&last_write_id);
        let (tx_command, mut rx_command) = mpsc::channel::<WsCommand>(32);
        let (tx_message, rx_message) = ws_ingress_channel();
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
                                if pump_retired.load(Ordering::Acquire) {
                                    continue;
                                }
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
                                // Keep reading the active response but never reuse a broken sink.
                                if matches!(result, Err(WsError::Io(_) | WsError::AlreadyClosed | WsError::ConnectionClosed)) {
                                    pump_retired.store(true, Ordering::Release);
                                }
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
                            if result.is_err() {
                                pump_retired.store(true, Ordering::Release);
                            }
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
                                    let interrupted_write = pending_write.take().is_some();
                                    pong_deadline = None;
                                    if let Some(ping) = pending_ping.take()
                                        && ping.deadline.is_some()
                                        && let Some(probe) = &active_probe
                                    {
                                        probe.ping_finished(ping.id, false);
                                    }
                                    // Never flush residual request data after interruption.
                                    // Otherwise drive the Close reply without delaying ingress
                                    // or replacing the peer's Close with a local write error.
                                    if !interrupted_write && read_grace_deadline.is_none() {
                                        let _ = std::future::poll_fn(|cx| Pin::new(&mut inner).poll_close(cx))
                                            .now_or_never();
                                    }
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

    pub(super) fn last_write_id(&self) -> usize {
        self.last_write_id.load(Ordering::Acquire)
    }

    pub(super) async fn send(
        &mut self,
        message: Message,
        idle_timeout: Duration,
        telemetry: Option<Arc<dyn crate::telemetry::WebsocketTelemetry>>,
    ) -> Result<(), ApiError> {
        // Own non-send evidence through reservation, cancellation and pump handoff.
        let (tx_result, rx_result) = oneshot::channel();
        let receipt = WsSendReceipt { tx_result: Some(tx_result), telemetry, dispatch_started: false };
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
        let prior_write_id = self.last_write_id();
        let write_deadline = Instant::now() + write_timeout;
        permit.send(WsCommand::Send { message, dispatch_guard, receipt });
        let (mut connection_lost, reason) = match tokio::time::timeout_at(write_deadline, rx_result).await {
            Ok(Ok(Ok(()))) => return Ok(()),
            Ok(Ok(Err(WsSendError::NotSent))) => {
                return Err(websocket_closed_before_dispatch());
            }
            Ok(Ok(Err(WsSendError::Admission(error)))) => return Err(ApiError::Transport(TransportError::Build(error))),
            Ok(Ok(Err(WsSendError::Socket(error)))) => (
                socket_error_loses_connection(&error),
                format!("Sending the request to the model failed: {error}."),
            ),
            // The reader or a close frame ended the write. What it saw is asked below.
            Ok(Ok(Err(WsSendError::OutcomeUnknown))) | Ok(Err(_)) => {
                (false, "Sending the request to the model was interrupted.".into())
            }
            Err(_) => (false, format!(
                "Sending the request to the model took longer than {} seconds.",
                write_timeout.as_secs(),
            )),
        };
        let recover_until = write_deadline.min(Instant::now() + WEBSOCKET_WRITE_ERROR_READ_GRACE);
        match self.end_during_send(prior_write_id, recover_until).await {
            Some(EndDuringSend::Rejected(rejection)) => return Err(rejection),
            Some(EndDuringSend::ConnectionLost) => connection_lost = true,
            None => {}
        }
        tracing::warn!(target: LOG_TARGET, connection_lost, %reason,
            "the outcome of a model request is unknown after its dispatch began");
        Err(if connection_lost {
            ApiError::dispatch_connection_lost()
        } else {
            ApiError::dispatch_outcome_unknown(reason)
        })
    }

    async fn end_during_send(
        &mut self,
        prior_write_id: usize,
        deadline: Instant,
    ) -> Option<EndDuringSend> {
        // Examine at most the first queued application frame. If it shows
        // progress, belongs to an earlier send, or is unrecognized, a later
        // rejection does not prove this dispatch was never accepted.
        let staged = if let Some(staged) = self.rx_message.try_recv() {
            staged
        } else {
            if Instant::now() >= deadline {
                return None;
            }
            match tokio::time::timeout_at(deadline, self.next()).await.ok()?? {
                Ok(staged) => staged,
                Err(WsReceiveFailure::Eof) => return Some(EndDuringSend::ConnectionLost),
                Err(WsReceiveFailure::Socket(error)) => {
                    return socket_error_loses_connection(&error).then_some(EndDuringSend::ConnectionLost);
                }
                Err(WsReceiveFailure::Local(_)) => return None,
            }
        };
        classify_end_during_send(staged, prior_write_id)
    }

    /// Never waits: a full queue already shows that the socket task is not draining it.
    pub(super) fn request_ping(&self, probe: &LinkProbe) {
        probe.requested();
        let _ = self.tx_command.try_send(WsCommand::Ping(probe.clone()));
    }

    /// Queue a diagnostic snapshot without borrowing the response reader while it runs. The
    /// receiver resolves once it was taken, or at once if it cannot be queued.
    pub(super) fn request_link_observation(&self, probe: &LinkProbe) -> oneshot::Receiver<()> {
        let (tx_observed, rx_observed) = oneshot::channel();
        probe.requested();
        let _ = self.tx_command.try_send(WsCommand::Observe(probe.clone(), tx_observed));
        rx_observed
    }

    pub(super) async fn next(&mut self) -> Option<Result<StagedWsMessage, WsReceiveFailure>> {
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

    pub(super) fn is_closed(&self) -> bool {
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

/// What the peer's side shows about a request whose write did not finish.
enum EndDuringSend {
    Rejected(ApiError),
    ConnectionLost,
}

fn classify_end_during_send(staged: StagedWsMessage, prior_write_id: usize) -> Option<EndDuringSend> {
    if staged.write_id != prior_write_id.wrapping_add(1) {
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
    match error {
        ApiError::WebsocketRejected { .. } => Some(EndDuringSend::Rejected(error)),
        ApiError::WebsocketClosed { code, .. } if ApiError::close_loses_connection(code) => {
            Some(EndDuringSend::ConnectionLost)
        }
        _ => None,
    }
}
