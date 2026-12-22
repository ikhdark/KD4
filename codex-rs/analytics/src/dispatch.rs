//! Bounds expanded telemetry before it reaches the single ordered sender.

use crate::accepted_lines::accepted_line_repo_hash_for_cwd;
use crate::events::TrackEventRequest;
use std::io;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::time::Instant;

pub(crate) const MAX_BATCH_EVENTS: usize = 32;
pub(crate) const MAX_BATCH_BYTES: usize = 256 * 1024;
pub(crate) const DISPATCH_QUEUE_BATCHES: usize = 8;
const MAX_REDUCTION_EVENTS: usize = MAX_BATCH_EVENTS * DISPATCH_QUEUE_BATCHES;
const MAX_REDUCTION_BYTES: usize = MAX_BATCH_BYTES * DISPATCH_QUEUE_BATCHES;
const ENRICHMENT_BUDGET: Duration = Duration::from_secs(1);
const PREFIX: &[u8] = b"{\"events\":[";
const SUFFIX: &[u8] = b"]}";
// Reserve one separator per event in addition to object framing.
const MAX_EVENT_BYTES: usize = MAX_BATCH_BYTES - PREFIX.len() - SUFFIX.len() - 1;

#[derive(Default)]
pub(crate) struct DispatchEvents {
    pending: Vec<DispatchEvent>,
    bytes: usize,
    pub(crate) dropped: bool,
}

impl DispatchEvents {
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn is_full(&self) -> bool {
        self.pending.len() == MAX_REDUCTION_EVENTS || self.bytes >= MAX_REDUCTION_BYTES
    }

    pub(crate) fn push(&mut self, event: TrackEventRequest) {
        self.push_with_repo(event, None);
    }

    pub(crate) fn push_with_repo(&mut self, event: TrackEventRequest, path: Option<PathBuf>) {
        if self.is_full() {
            self.dropped = true;
            return;
        }
        let isolated = event.should_send_in_isolated_request();
        let available = MAX_EVENT_BYTES.min(MAX_REDUCTION_BYTES - self.bytes - 1);
        let Some(json) = bounded_json(&event, available) else {
            self.dropped = true;
            return;
        };
        let charge = json.len() + 1;
        let (payload, charge) = if let Some(path) = path {
            let charge = charge.saturating_add(path.as_os_str().len());
            if charge > available {
                self.dropped = true;
                return;
            }
            (EventPayload::NeedsRepo { event: Box::new(event), path }, charge)
        } else {
            (EventPayload::Ready(json), charge)
        };
        self.bytes += charge;
        self.pending.push(DispatchEvent { payload, charge, isolated });
    }

    pub(crate) fn into_batches(self) -> impl Iterator<Item = Vec<DispatchEvent>> {
        let mut pending = self.pending.into_iter().peekable();
        std::iter::from_fn(move || {
            let first = pending.next()?;
            let mut bytes = first.charge + PREFIX.len() + SUFFIX.len();
            let isolated = first.isolated;
            let mut batch = vec![first];
            if !isolated {
                while batch.len() < MAX_BATCH_EVENTS
                    && pending.peek().is_some_and(|event| {
                        !event.isolated && bytes + event.charge <= MAX_BATCH_BYTES
                    })
                {
                    let Some(event) = pending.next() else { break };
                    bytes += event.charge;
                    batch.push(event);
                }
            }
            Some(batch)
        })
    }
}

pub(crate) struct DispatchEvent {
    payload: EventPayload,
    charge: usize,
    isolated: bool,
}

enum EventPayload {
    Ready(Vec<u8>),
    NeedsRepo { event: Box<TrackEventRequest>, path: PathBuf },
}

struct BoundedJson {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for BoundedJson {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() > self.limit - self.bytes.len() {
            return Err(io::Error::other("analytics event exceeds byte budget"));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn bounded_json(event: &TrackEventRequest, limit: usize) -> Option<Vec<u8>> {
    let mut sink = BoundedJson { bytes: Vec::new(), limit };
    serde_json::to_writer(&mut sink, event).ok()?;
    Some(sink.bytes)
}

pub(crate) struct RepositoryEnricher {
    // A lookup that outlives the send budget remains owned by this permit
    // until it finishes; the sender does not pile up detached filesystem work.
    available: Arc<Semaphore>,
}

impl Default for RepositoryEnricher {
    fn default() -> Self {
        Self { available: Arc::new(Semaphore::new(1)) }
    }
}

impl RepositoryEnricher {
    pub(crate) async fn prepare(&self, events: Vec<DispatchEvent>) -> (Option<Vec<u8>>, bool) {
        let deadline = Instant::now() + ENRICHMENT_BUDGET;
        let mut payload = PREFIX.to_vec();
        let mut dropped = false;
        for event in events {
            let json = match event.payload {
                EventPayload::Ready(json) => Some(json),
                EventPayload::NeedsRepo { event, path } => {
                    let event = self.enrich(*event, path, deadline).await;
                    bounded_json(&event, MAX_EVENT_BYTES)
                }
            };
            let Some(json) = json else {
                dropped = true;
                continue;
            };
            let separator = usize::from(payload.len() != PREFIX.len());
            if payload.len() + separator + json.len() + SUFFIX.len() > MAX_BATCH_BYTES {
                dropped = true;
                continue;
            }
            if separator != 0 {
                payload.push(b',');
            }
            payload.extend_from_slice(&json);
        }
        if payload.len() == PREFIX.len() {
            return (None, dropped);
        }
        payload.extend_from_slice(SUFFIX);
        (Some(payload), dropped)
    }

    async fn enrich(
        &self,
        event: TrackEventRequest,
        path: PathBuf,
        deadline: Instant,
    ) -> TrackEventRequest {
        let permit = if Instant::now() < deadline {
            Arc::clone(&self.available).try_acquire_owned().ok()
        } else {
            None
        };
        let Some(permit) = permit else {
            return event;
        };
        // Keep the un-enriched accepted-line event for a lookup timeout.
        if let TrackEventRequest::AcceptedLineFingerprints(mut event) = event {
            let lookup = tokio::spawn(async move {
                let _permit = permit;
                accepted_line_repo_hash_for_cwd(&path).await
            });
            event.event_params.repo_hash = tokio::time::timeout_at(deadline, lookup)
                .await.ok().and_then(Result::ok).flatten();
            return TrackEventRequest::AcceptedLineFingerprints(event);
        }
        event
    }
}
