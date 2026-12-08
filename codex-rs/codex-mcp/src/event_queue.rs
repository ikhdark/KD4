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

/// A missing required event ends the stream explicitly, never as a successful
/// terminal receipt. No disk spill or unbounded reply task is needed to fail.
/// The unsent event is boxed so only failures pay for carrying it back.
pub fn try_send_event(
    sender: &Sender<Event>,
    event: Event,
) -> Result<(), Box<async_channel::TrySendError<Event>>> {
    if !event_fits_budget(&event) {
        sender.close();
        return Err(Box::new(async_channel::TrySendError::Closed(event)));
    }
    sender
        .try_send(event)
        .inspect_err(|_| {
            sender.close();
        })
        .map_err(Box::new)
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
}

/// Ordinary required events may backpressure briefly; a frozen consumer cannot
/// hold pipe drains, startup or cancellation progress indefinitely. Required
/// events are never refused for size: resumed-session startup history, image
/// results and large diffs legitimately exceed the live-publication budget.
pub async fn send_event(sender: &Sender<Event>, event: Event) -> Result<(), SendEventError> {
    match sender.try_send(event) {
        Ok(()) => Ok(()),
        Err(async_channel::TrySendError::Closed(_)) => Err(SendEventError::Closed),
        Err(async_channel::TrySendError::Full(event)) => {
            match tokio::time::timeout(std::time::Duration::from_secs(5), sender.send(event)).await {
                Ok(result) => result.map_err(|_| SendEventError::Closed),
                Err(_) => {
                    sender.close();
                    Err(SendEventError::TimedOut)
                }
            }
        }
    }
}

