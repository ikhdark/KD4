//! Owns one staged request write with the proof of whether it reached the sink.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;

use bytes::Bytes;
use codex_http_client::DISPATCH_NOT_ADMITTED;
use codex_websocket_client::WebSocketConnection;
use futures::Sink;
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::Error as WsError;
use tokio_tungstenite::tungstenite::Message;
use tungstenite::protocol::frame::Fragment;
use tungstenite::protocol::frame::Frame;
use tungstenite::protocol::frame::coding::Data as OpData;

/// Request text the socket task compresses in one poll before it yields.
const WEBSOCKET_COMPRESSION_STEP_BYTES: usize = 64 * 1024;

/// Until the request is handed to the sink, dropping the command proves it was
/// never sent. After the handoff, its outcome can be unknown even if the pump exits.
pub(super) struct WsSendReceipt {
    pub(super) tx_result: Option<oneshot::Sender<Result<(), WsSendError>>>,
    pub(super) telemetry: Option<Arc<dyn crate::telemetry::WebsocketTelemetry>>,
    pub(super) dispatch_started: bool,
}

impl WsSendReceipt {
    pub(super) fn is_closed(&self) -> bool {
        self.tx_result.as_ref().is_none_or(oneshot::Sender::is_closed)
    }

    pub(super) fn finish(mut self, result: Result<(), WsSendError>) {
        self.resolve(result);
    }

    fn resolve(&mut self, result: Result<(), WsSendError>) {
        let Some(tx_result) = self.tx_result.take() else { return };
        // Notify before releasing the caller to retry. Even a dropped receiver
        // cannot turn a command discarded before handoff into a provider call.
        if matches!(&result, Err(WsSendError::NotSent | WsSendError::Admission(_)))
            && let Some(observer) = &self.telemetry
            && std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                observer.on_ws_request_not_sent();
            })).is_err()
        {
            tracing::warn!(target: super::LOG_TARGET, "websocket non-send observer failed");
        }
        let _ = tx_result.send(result);
    }
}

impl Drop for WsSendReceipt {
    fn drop(&mut self) {
        self.resolve(Err(if self.dispatch_started {
            WsSendError::OutcomeUnknown
        } else {
            WsSendError::NotSent
        }));
    }
}

#[derive(Debug)]
pub(super) enum WsSendError {
    Admission(String),
    NotSent,
    OutcomeUnknown,
    Socket(WsError),
}

pub(super) struct PendingWsSend {
    message: Option<Message>,
    /// A large text for a compressed connection and the offset of its next
    /// piece. The socket joins the pieces into the one frame an unsplit send
    /// produces, so each poll compresses a bounded amount and the peer is sent
    /// nothing before the last piece.
    pieces: Option<(Bytes, usize)>,
    dispatch_guard: Option<Arc<dyn codex_http_client::RequestDispatchGuard>>,
    pub(super) receipt: WsSendReceipt,
}

impl PendingWsSend {
    pub(super) fn new(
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

    pub(super) fn poll(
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
                DISPATCH_NOT_ADMITTED.into(),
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
