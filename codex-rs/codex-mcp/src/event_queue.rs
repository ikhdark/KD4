//! Admission shared by core and MCP producers of the core event stream.
use async_channel::Sender;
use codex_protocol::protocol::Event;

const REQUIRED_EVENT_QUEUE_CAPACITY: usize = 1024;
/// One extra slot keeps optional progress from reducing required event capacity.
pub const EVENT_QUEUE_CAPACITY: usize = REQUIRED_EVENT_QUEUE_CAPACITY + 1;
pub const MAX_EVENT_BYTES: usize = 256 * 1024;

// Serialize advisory admission checks across MCP senders. Required senders
// never take this lock; contended tool progress offers can simply be dropped.
static OPTIONAL_EVENT_ADMISSION: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Count serialized payload without allocating another representation.
pub fn event_fits_budget(event: &Event) -> bool {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            if self.0 > MAX_EVENT_BYTES {
                return Err(std::io::Error::other(
                    "event exceeds live publication budget",
                ));
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Counter(0), event).is_ok()
}

/// Why this module ended a stream that still owed a required event: the queue
/// stayed full until the required-send deadline. The work behind that event is
/// not undone; only its live delivery is incomplete.
pub const CONSUMER_STALLED: &str = "consumer_stalled";

/// Where the recovering side should look before regenerating anything.
pub const DELIVERY_RECOVERY: &str = "Live delivery ended early; completed work is not undone. Items persisted before live publication remain in the thread's durable history: recover from that record instead of regenerating.";

// Streams this module closed. An entry keeps one sender so the closed channel is
// recognised by identity. It is released once no other sender could ask, so a
// retired queue is not retained.
static DELIVERY_CLOSURES: std::sync::Mutex<Vec<Sender<Event>>> =
    std::sync::Mutex::new(Vec::new());
static DELIVERY_CLOSURE_COUNT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

fn with_delivery_closures<T>(
    visit: impl FnOnce(&mut Vec<Sender<Event>>) -> T,
) -> T {
    let mut closures = DELIVERY_CLOSURES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    closures.retain(|channel| channel.sender_count() > 1);
    let result = visit(&mut closures);
    DELIVERY_CLOSURE_COUNT.store(closures.len(), std::sync::atomic::Ordering::Relaxed);
    result
}

/// Whether this module closed `sender`'s stream, rather than shutdown or its
/// consumer.
pub fn delivery_incomplete(sender: &Sender<Event>) -> bool {
    with_delivery_closures(|closures| {
        closures.iter().any(|channel| channel.same_channel(sender))
    })
}

/// Only the call that actually closes the stream records and reports it.
fn close_delivery_incomplete(
    sender: &Sender<Event>,
    submission_id: &str,
    event_kind: &str,
) {
    if !sender.close() {
        return;
    }
    with_delivery_closures(|closures| closures.push(sender.clone()));
    if let Some(metrics) = codex_otel::global() {
        let _ = metrics.counter(
            "codex.event_channel.delivery_incomplete",
            1,
            &[("reason", CONSUMER_STALLED)],
        );
    }
    tracing::warn!(
        event.name = "codex.event_channel.delivery_incomplete",
        reason = CONSUMER_STALLED,
        %submission_id,
        event_kind,
        queued = sender.len(),
        "{DELIVERY_RECOVERY}"
    );
}

/// At most one optional event can be waiting in a queue, and a busy queue
/// never waits for optional traffic. Keeping it in the same FIFO preserves the
/// order of accepted progress relative to required events.
pub(crate) fn offer_optional_event(sender: &Sender<Event>, event: Event) {
    if !sender.is_empty() || sender.capacity() == Some(1) || !event_fits_budget(&event) {
        return;
    }
    let Ok(_admission) = OPTIONAL_EVENT_ADMISSION.try_lock() else {
        return;
    };
    if sender.is_empty() {
        let _ = sender.try_send(event);
    }
}

/// Explicit refresh notifications are correlated with a request and retain
/// required delivery. Background startup status is advisory; it must neither
/// wait for queue space nor end the thread's event stream.
pub(crate) async fn send_startup_event(sender: &Sender<Event>, event: Event, explicit_refresh: bool) {
    if explicit_refresh {
        let _ = send_event(sender, event).await;
        return;
    }

    if !event_fits_budget(&event) {
        return;
    }

    // Leave headroom in the thread queue for required events. This lock is
    // never held across an await or event serialization.
    let _admission = OPTIONAL_EVENT_ADMISSION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if sender
        .capacity()
        .is_some_and(|capacity| capacity > 1 && sender.len() >= capacity - 1)
    {
        return;
    }
    let _ = sender.try_send(event);
}

#[derive(Debug, thiserror::Error)]
pub enum SendEventError {
    #[error("sending into a closed channel")]
    Closed,
    #[error("required event queue remained full until the send deadline")]
    TimedOut,
    #[error("sending into a stream closed after incomplete required delivery ({CONSUMER_STALLED})")]
    DeliveryIncomplete,
}

/// A later sender learns why the stream ended instead of an indistinct close.
fn closed_send_error(sender: &Sender<Event>) -> SendEventError {
    if delivery_incomplete(sender) {
        SendEventError::DeliveryIncomplete
    } else {
        SendEventError::Closed
    }
}

/// Ordinary required events may backpressure briefly; a frozen consumer cannot
/// hold pipe drains, startup or cancellation progress indefinitely. Required
/// events are never refused for size: resumed-session startup history, image
/// results and large diffs legitimately exceed the live-publication budget.
pub async fn send_event(sender: &Sender<Event>, event: Event) -> Result<(), SendEventError> {
    if DELIVERY_CLOSURE_COUNT.load(std::sync::atomic::Ordering::Relaxed) != 0 {
        // Release recorded streams whose owners are gone without waiting for
        // another closure or lookup.
        with_delivery_closures(|_| ());
    }
    match sender.try_send(event) {
        Ok(()) => Ok(()),
        Err(async_channel::TrySendError::Closed(_)) => Err(closed_send_error(sender)),
        Err(async_channel::TrySendError::Full(event)) => {
            let undelivered = (event.id.clone(), event.msg.to_string());
            match tokio::time::timeout(std::time::Duration::from_secs(5), sender.send(event)).await {
                Ok(result) => result.map_err(|_| closed_send_error(sender)),
                Err(_) => {
                    close_delivery_incomplete(
                        sender,
                        &undelivered.0,
                        &undelivered.1,
                    );
                    Err(SendEventError::TimedOut)
                }
            }
        }
    }
}

