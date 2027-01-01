//! Owns the memory credit an outbound message holds until the peer acknowledges it.

use std::sync::Arc;

use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::protocol::ClientId;
use super::protocol::ServerEvent;
use super::protocol::StreamId;
use super::segment;

pub(in crate::transport) struct QueuedServerEnvelope {
    pub(in crate::transport) event: ServerEvent,
    pub(super) prepared: Option<segment::PreparedServerMessage>,
    pub(super) observation: Option<super::delivery_observation::MessageObservation>,
    pub(in crate::transport) client_id: ClientId,
    pub(in crate::transport) stream_id: StreamId,
    pub(in crate::transport) write_complete_tx: Option<oneshot::Sender<std::time::Instant>>,
    pub(in crate::transport) delivery_failure: Option<CancellationToken>,
    // Shared by every segment; released only after physical write and ACK (or
    // explicit stream retirement). Admission happens in the per-stream owner.
    pub(in crate::transport) replay_credit: Arc<ReplayCredit>,
}

pub(in crate::transport) struct ReplayCredit {
    pub(in crate::transport) _stream: Option<tokio::sync::OwnedSemaphorePermit>,
    pub(in crate::transport) _global: tokio::sync::OwnedSemaphorePermit,
    pub(in crate::transport) _bytes: tokio::sync::OwnedSemaphorePermit,
    pub(in crate::transport) attempted_frames: std::sync::atomic::AtomicUsize,
}

impl ReplayCredit {
    pub(super) fn mark_feed_attempted(&self, segment_id: Option<usize>) {
        self.attempted_frames.fetch_max(
            segment_id.unwrap_or_default() + 1,
            std::sync::atomic::Ordering::Release,
        );
    }

    pub(super) fn feed_attempted(&self, segment_id: Option<usize>) -> bool {
        self.attempted_frames.load(std::sync::atomic::Ordering::Acquire)
            > segment_id.unwrap_or_default()
    }
}

pub(super) const REPLAY_BYTE_BUDGET: usize = 512 * 1024 * 1024;

pub(super) const STATUS_REPLAY_BYTE_BUDGET: usize = 8 * 1024 * 1024;

pub(super) const STATUS_REPLAY_SLOTS: usize = 16;

pub(super) fn replay_byte_cost(message_bytes: usize, client: &ClientId, stream: &StreamId) -> Option<u32> {
    // Account for base64 and escaped routing/metadata for each possible frame.
    // Use the same size layout as the writer, with its largest possible
    // sequence number, rather than charging all messages for 1,024 frames.
    let segments = segment::server_message_replay_segments(message_bytes, client, stream);
    let frame_overhead = segment::server_routing_bytes(client, stream).checked_add(4096 - 256)?;
    let bytes = message_bytes.checked_mul(2)?
        .checked_add(frame_overhead.checked_mul(segments)?)?;
    (bytes <= REPLAY_BYTE_BUDGET / 2).then(|| u32::try_from(bytes).ok()).flatten()
}

pub(super) fn status_replay_byte_cost(client: &ClientId, stream: &StreamId) -> Option<u32> {
    // Pong has no application body or segmentation; only the two escaped
    // routing identifiers and fixed envelope overhead are retained.
    let bytes = client.0.len().checked_add(stream.0.len())?.checked_mul(6)?.checked_add(256)?;
    (bytes <= STATUS_REPLAY_BYTE_BUDGET).then(|| u32::try_from(bytes).ok()).flatten()
}
