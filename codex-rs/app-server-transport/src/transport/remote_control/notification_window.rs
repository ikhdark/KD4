//! Owns the journal row that stands for many delivered notifications of one stream.
//!
//! Responses, requests and turn boundaries are journaled frame by frame. Other
//! notifications outnumber them by hundreds to one and no reader joins them to
//! anything, so each stream reports them as one row per window of activity.

use super::websocket::journal_ns;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::time::Duration;
use std::time::Instant;

const WINDOW: Duration = Duration::from_secs(10);

/// What happened to one notification, or to the stream that carries them.
pub(super) enum NotificationEvent {
    Dequeued { category: String, bytes: usize, queue_wait: Option<Duration> },
    Flushed { seq_id: u64, buffer_age: Duration },
    NotFlushed { seq_id: u64 },
    Acknowledged { seq_id: u64, since_buffered: Duration },
    /// The client asked whether this stream is alive. The only evidence of its
    /// presence between requests: the relay acknowledges for an absent client.
    ClientPing,
}

#[derive(Default, serde::Serialize)]
struct CategoryTotals {
    messages: u64,
    bytes: u64,
}

struct Window {
    started: Instant,
    last: Instant,
    seq_ids: Option<(u64, u64)>,
    categories: BTreeMap<String, CategoryTotals>,
    queue_wait_max: Duration,
    frames_flushed: u64,
    frames_not_flushed: u64,
    buffer_age_max: Duration,
    frames_acknowledged: u64,
    ack_total: Duration,
    ack_max: Duration,
    pings: u64,
    last_ping: Option<Instant>,
}

impl Window {
    fn new(now: Instant) -> Self {
        Self {
            started: now,
            last: now,
            seq_ids: None,
            categories: BTreeMap::new(),
            queue_wait_max: Duration::ZERO,
            frames_flushed: 0,
            frames_not_flushed: 0,
            buffer_age_max: Duration::ZERO,
            frames_acknowledged: 0,
            ack_total: Duration::ZERO,
            ack_max: Duration::ZERO,
            pings: 0,
            last_ping: None,
        }
    }

    fn add(&mut self, now: Instant, event: NotificationEvent) {
        self.last = now;
        let seq_id = match event {
            NotificationEvent::Dequeued { category, bytes, queue_wait } => {
                let totals = self.categories.entry(category).or_default();
                totals.messages += 1;
                totals.bytes += bytes as u64;
                self.queue_wait_max = self.queue_wait_max.max(queue_wait.unwrap_or_default());
                return;
            }
            NotificationEvent::ClientPing => {
                self.pings += 1;
                self.last_ping = Some(now);
                return;
            }
            NotificationEvent::Flushed { seq_id, buffer_age } => {
                self.frames_flushed += 1;
                self.buffer_age_max = self.buffer_age_max.max(buffer_age);
                seq_id
            }
            NotificationEvent::NotFlushed { seq_id } => {
                self.frames_not_flushed += 1;
                seq_id
            }
            NotificationEvent::Acknowledged { seq_id, since_buffered } => {
                self.frames_acknowledged += 1;
                self.ack_total += since_buffered;
                self.ack_max = self.ack_max.max(since_buffered);
                seq_id
            }
        };
        let (first, last) = self.seq_ids.unwrap_or((seq_id, seq_id));
        self.seq_ids = Some((first.min(seq_id), last.max(seq_id)));
    }

    fn record(self, stream_key: &str, connection_id: u64) {
        let ns = |duration: Duration| u64::try_from(duration.as_nanos()).ok();
        let _ = codex_protocol::timing::observations::record(
            "mobile_notification_window", "", "", "",
            serde_json::json!({
                "schema_version": 1,
                "boundary": "relay_socket_and_ack_not_phone_receipt",
                "connection_id": connection_id,
                "stream_key_sha256": stream_key,
                "window_started_ns": journal_ns(self.started),
                "window_ended_ns": journal_ns(self.last),
                "first_seq_id": self.seq_ids.map(|(first, _)| first),
                "last_seq_id": self.seq_ids.map(|(_, last)| last),
                "categories": self.categories,
                "queue_wait_max_ns": ns(self.queue_wait_max),
                "frames_flushed": self.frames_flushed,
                "frames_not_flushed": self.frames_not_flushed,
                "buffer_age_max_ns": ns(self.buffer_age_max),
                "frames_acknowledged": self.frames_acknowledged,
                "buffer_to_ack_total_ns": ns(self.ack_total),
                "buffer_to_ack_max_ns": ns(self.ack_max),
                "client_pings": self.pings,
                "last_client_ping_ns": self.last_ping.and_then(journal_ns),
            }),
        );
    }
}

/// The open window of one stream. An event that finds it full of time closes it;
/// the last one closes with the stream.
pub(super) struct NotificationWindow {
    stream_key: Arc<str>,
    connection_id: u64,
    open: Mutex<Option<Window>>,
}

impl NotificationWindow {
    pub(super) fn new(stream_key: Arc<str>, connection_id: u64) -> Self {
        Self { stream_key, connection_id, open: Mutex::new(None) }
    }

    pub(super) fn add(&self, event: NotificationEvent) {
        let now = Instant::now();
        let closed = {
            let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
            let closed = open.take_if(|window| now.duration_since(window.started) >= WINDOW);
            open.get_or_insert_with(|| Window::new(now)).add(now, event);
            closed
        };
        // Never append to the journal under a lock that delivery waits for.
        if let Some(window) = closed {
            window.record(&self.stream_key, self.connection_id);
        }
    }
}

impl Drop for NotificationWindow {
    fn drop(&mut self) {
        let open = self.open.get_mut().unwrap_or_else(PoisonError::into_inner);
        if let Some(window) = open.take() {
            window.record(&self.stream_key, self.connection_id);
        }
    }
}
