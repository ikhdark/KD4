//! Count and logical-payload bounds for decoded response queues.
//!
//! Each API/core stage has 32 MiB, hence at most 64 MiB across both queues.
//! Raw ingress, one in-flight decoded event per producer, active item assembly,
//! retained history, and a terminal error are separate owners, not an RSS bound.

mod payload_charge;

use crate::ApiError;
use crate::ResponseEvent;
use std::num::NonZeroU64;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio::time::Instant;

use codex_protocol::timing::ResponseQueueTiming;
pub use payload_charge::response_item_payload_bytes;
use payload_charge::payload_bytes;

pub const EVENT_EXCEEDS_PAYLOAD_LIMIT: &str = "decoded response event exceeds the queue payload limit";

pub const RESPONSE_EVENT_QUEUE_BYTES: usize = 32 * 1024 * 1024;

struct QueuedEvent<E> {
    event: Result<ResponseEvent, E>,
    payload_bytes: usize,
    delivery_tag: Option<NonZeroU64>,
    _bytes: OwnedSemaphorePermit,
    enqueued_at: Instant,
}

/// Immutable payload and its charge travel together across queue boundaries.
pub struct ChargedResponseEvent<E> {
    event: Result<ResponseEvent, E>,
    payload_bytes: usize,
    delivery_tag: Option<NonZeroU64>,
}

impl<E> From<Result<ResponseEvent, E>> for ChargedResponseEvent<E> {
    fn from(event: Result<ResponseEvent, E>) -> Self {
        let payload_bytes = payload_bytes(&event);
        Self { event, payload_bytes, delivery_tag: None }
    }
}

impl<E> ChargedResponseEvent<E> {
    pub fn event(&self) -> &Result<ResponseEvent, E> { &self.event }
    pub fn payload_bytes(&self) -> usize { self.payload_bytes }
    pub fn into_event(self) -> Result<ResponseEvent, E> { self.event }

    /// Per-channel diagnostic identity; not part of the payload or its charge.
    pub fn set_delivery_tag(&mut self, tag: NonZeroU64) {
        self.delivery_tag = Some(tag);
    }

    pub fn delivery_tag(&self) -> Option<NonZeroU64> {
        self.delivery_tag
    }

    /// Error conversion cannot change a successful payload. Errors carry no
    /// payload charge, so crossing an error-domain boundary needs no rescan.
    pub fn map_err<F>(self, transform: impl FnOnce(E) -> F) -> ChargedResponseEvent<F> {
        ChargedResponseEvent {
            event: self.event.map_err(transform),
            payload_bytes: self.payload_bytes,
            delivery_tag: self.delivery_tag,
        }
    }

    /// Transformations invalidate the charge; unchanged events never call this.
    pub fn map(self, transform: impl FnOnce(Result<ResponseEvent, E>) -> Result<ResponseEvent, E>) -> Self {
        transform(self.event).into()
    }
}

#[derive(Default)]
struct EnqueueTiming {
    events: AtomicU64,
    wait_ns: AtomicU64,
    max_wait_ns: AtomicU64,
}

impl EnqueueTiming {
    fn record(&self, elapsed_ns: u64) {
        self.events.fetch_add(1, Ordering::Relaxed);
        let _ = self
            .wait_ns
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
                Some(value.saturating_add(elapsed_ns))
            });
        self.max_wait_ns.fetch_max(elapsed_ns, Ordering::Relaxed);
    }
}

pub struct ResponseEventSender<E> {
    tx: mpsc::Sender<QueuedEvent<E>>,
    bytes: Arc<Semaphore>,
    limit: usize,
    timing: Arc<EnqueueTiming>,
}

pub struct ResponseEventReceiver<E> {
    rx: mpsc::Receiver<QueuedEvent<E>>,
    bytes: Arc<Semaphore>,
    enqueue_timing: Arc<EnqueueTiming>,
    timing: ResponseQueueTiming,
    timing_observer: Option<Box<dyn FnOnce(ResponseQueueTiming) + Send + Sync>>,
}

pub fn response_event_channel<E>(
    capacity: usize,
) -> (ResponseEventSender<E>, ResponseEventReceiver<E>) {
    let limit = RESPONSE_EVENT_QUEUE_BYTES;
    assert!(limit > 0 && limit <= u32::MAX as usize);
    let (tx, rx) = mpsc::channel(capacity);
    let bytes = Arc::new(Semaphore::new(limit));
    let timing = Arc::new(EnqueueTiming::default());
    (
        ResponseEventSender {
            tx,
            bytes: bytes.clone(),
            limit,
            timing: Arc::clone(&timing),
        },
        ResponseEventReceiver {
            rx,
            bytes,
            enqueue_timing: timing,
            timing: ResponseQueueTiming::default(),
            timing_observer: None,
        },
    )
}

impl<E> Clone for ResponseEventSender<E> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            bytes: self.bytes.clone(),
            limit: self.limit,
            timing: Arc::clone(&self.timing),
        }
    }
}

impl<E> ResponseEventSender<E> {
    pub fn capacity(&self) -> usize {
        self.tx.capacity()
    }
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
    pub async fn closed(&self) {
        self.tx.closed().await
    }

    pub fn is_backpressured(&self, payload_bytes: usize) -> bool {
        self.tx.capacity() == 0 || payload_bytes > self.bytes.available_permits()
    }


    pub async fn send(&self, event: Result<ResponseEvent, E>) -> Result<(), ApiError> {
        self.send_charged(event.into()).await
    }

    pub async fn send_charged(&self, charged: ChargedResponseEvent<E>) -> Result<(), ApiError> {
        let ChargedResponseEvent { event, payload_bytes: size, delivery_tag } = charged;
        if size > self.limit {
            return Err(ApiError::invalid_response(format!(
                "decoded response event exceeds the {}-byte payload limit",
                self.limit,
            )));
        }
        let started = Instant::now();
        // Always acquire bytes before a count slot. Drop closes the semaphore,
        // and cancellation drops either permit, including while count-blocked.
        let permit = tokio::select! {
            biased;
            _ = self.tx.closed() => return Err(consumer_closed()),
            permit = self.bytes.clone().acquire_many_owned(size as u32) => {
                permit.map_err(|_| consumer_closed())?
            }
        };
        let slot = self.tx.reserve().await.map_err(|_| consumer_closed())?;
        let enqueued_at = Instant::now();
        self.timing
            .record(nanos(enqueued_at.duration_since(started)));
        slot.send(QueuedEvent {
            event,
            payload_bytes: size,
            delivery_tag,
            _bytes: permit,
            enqueued_at,
        });
        Ok(())
    }

    pub fn try_send(&self, event: Result<ResponseEvent, E>) -> Result<(), ApiError> {
        let size = payload_bytes(&event);
        if size > self.limit {
            return Err(ApiError::invalid_response(
                EVENT_EXCEEDS_PAYLOAD_LIMIT,
            ));
        }
        let permit = self
            .bytes
            .clone()
            .try_acquire_many_owned(size as u32)
            .map_err(|_| ApiError::Stream("response event queue has no byte capacity".into()))?;
        let slot = self
            .tx
            .try_reserve()
            .map_err(|_| ApiError::Stream("response event queue is full or closed".into()))?;
        let enqueued_at = Instant::now();
        self.timing.record(0);
        slot.send(QueuedEvent {
            event,
            payload_bytes: size,
            delivery_tag: None,
            _bytes: permit,
            enqueued_at,
        });
        Ok(())
    }
}

pub(crate) fn consumer_closed() -> ApiError {
    ApiError::Stream("response event consumer dropped".into())
}

impl<E> ResponseEventReceiver<E> {
    /// One bounded receipt at terminal dequeue or consumer drop. Installing an
    /// observer never changes channel capacity, polling, or cancellation.
    pub fn observe_timing(
        &mut self,
        observer: impl FnOnce(ResponseQueueTiming) + Send + Sync + 'static,
    ) {
        assert!(
            self.timing_observer.is_none(),
            "queue observer already installed"
        );
        self.timing_observer = Some(Box::new(observer));
    }

    fn receive(&mut self, queued: QueuedEvent<E>) -> ChargedResponseEvent<E> {
        let elapsed = nanos(queued.enqueued_at.elapsed());
        self.timing.dequeued_events = self.timing.dequeued_events.saturating_add(1);
        self.timing.queue_residence_ns = self.timing.queue_residence_ns.saturating_add(elapsed);
        self.timing.max_queue_residence_ns = self.timing.max_queue_residence_ns.max(elapsed);
        if matches!(&queued.event, Ok(ResponseEvent::Completed { .. }) | Err(_)) {
            self.timing.terminal_received = true;
            self.finish_timing();
        }
        ChargedResponseEvent {
            event: queued.event,
            payload_bytes: queued.payload_bytes,
            delivery_tag: queued.delivery_tag,
        }
    }

    fn finish_timing(&mut self) {
        if let Some(observer) = self.timing_observer.take() {
            self.timing.enqueued_events = self.enqueue_timing.events.load(Ordering::Relaxed);
            self.timing.enqueue_wait_ns = self.enqueue_timing.wait_ns.load(Ordering::Relaxed);
            self.timing.max_enqueue_wait_ns =
                self.enqueue_timing.max_wait_ns.load(Ordering::Relaxed);
            observer(self.timing.clone());
        }
    }

    pub fn len(&self) -> usize {
        self.rx.len()
    }
    pub fn is_empty(&self) -> bool {
        self.rx.is_empty()
    }

    pub async fn recv(&mut self) -> Option<Result<ResponseEvent, E>> {
        let queued = self.rx.recv().await?;
        Some(self.receive(queued).into_event())
    }

    pub fn poll_recv_charged(&mut self, cx: &mut Context<'_>) -> Poll<Option<ChargedResponseEvent<E>>> {
        match Pin::new(&mut self.rx).poll_recv(cx) {
            Poll::Ready(Some(queued)) => Poll::Ready(Some(self.receive(queued))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }

    pub fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<ResponseEvent, E>>> {
        self.poll_recv_charged(cx).map(|event| event.map(ChargedResponseEvent::into_event))
    }
}

impl<E> Drop for ResponseEventReceiver<E> {
    fn drop(&mut self) {
        self.bytes.close();
        self.finish_timing();
    }
}

fn nanos(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}
