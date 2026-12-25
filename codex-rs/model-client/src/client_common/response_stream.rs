//! Owns the consumer side of one model response stream, including cancellation when it is dropped.

use std::pin::Pin;
use std::sync::Arc;
use std::task::Context;
use std::task::Poll;

use codex_api::ResponseAttemptIdentity;
use codex_api::ResponseEvent;
use codex_api::response_event_channel::ResponseEventReceiver;
use codex_protocol::error::Result;
use codex_turn_timing::TurnTimingState;
use futures::Stream;
use tokio_util::sync::CancellationToken;

pub struct ResponseStream {
    pub rx_event: ResponseEventReceiver<codex_protocol::error::CodexErr>,
    pub attempt_identity: Option<ResponseAttemptIdentity>,
    /// Signals the mapper task that the consumer stopped polling before the
    /// provider stream reached its own terminal event.
    pub consumer_dropped: CancellationToken,
    pub(crate) text_delivery: Option<Arc<TurnTimingState>>,
    pub(crate) received_nonempty_text: bool,
    /// A retained request capture that overlapped dispatch. It is joined before
    /// the first event is delivered; a capture failure is delivered as that
    /// capture's own non-retryable error instead of any provider event.
    pub(crate) pending_capture: Option<crate::client::PendingRequestCapture>,
    pub(crate) capture_failed: bool,
}

impl ResponseStream {
    pub fn attempt_identity(&self) -> Option<&ResponseAttemptIdentity> {
        self.attempt_identity.as_ref()
    }
}

impl Stream for ResponseStream {
    type Item = Result<ResponseEvent>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.capture_failed {
            return Poll::Ready(None);
        }
        if let Some(capture) = self.pending_capture.as_mut() {
            let joined = match std::future::Future::poll(capture.as_mut(), cx) {
                Poll::Ready(joined) => joined,
                Poll::Pending => return Poll::Pending,
            };
            self.pending_capture = None;
            if let Err(error) = joined {
                self.capture_failed = true;
                self.consumer_dropped.cancel();
                // Drop queued provider events and wake a mapper blocked on a send.
                // No text inventory can be certified when this gate never opened.
                self.rx_event = codex_api::response_event_channel::response_event_channel(1).1;
                return Poll::Ready(Some(Err(error)));
            }
        }
        if self.text_delivery.is_none() {
            return self.rx_event.poll_recv(cx);
        }
        let event = match self.rx_event.poll_recv_charged(cx) {
            Poll::Ready(Some(event)) => event,
            Poll::Ready(None) => return Poll::Ready(None),
            Poll::Pending => return Poll::Pending,
        };
        let finish_text_delivery = match event.event() {
            Ok(ResponseEvent::OutputTextDelta(text)) if !text.is_empty() => {
                self.received_nonempty_text = true;
                if let Some(timing) = &self.text_delivery {
                    timing.record_text_received(event.delivery_tag(), text);
                }
                false
            }
            Ok(ResponseEvent::Completed { .. }) => true,
            // A drained empty failure leaves no partial text inventory to certify.
            Err(_) => !self.received_nonempty_text,
            _ => false,
        };
        if finish_text_delivery && let Some(timing) = self.text_delivery.take() {
            timing.finish_text_delivery_stream();
        }
        Poll::Ready(Some(event.into_event()))
    }
}

impl Drop for ResponseStream {
    fn drop(&mut self) {
        self.consumer_dropped.cancel();
    }
}
