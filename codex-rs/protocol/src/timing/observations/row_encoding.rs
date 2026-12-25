//! Encodes one bounded observation row.

use std::io::Write;

use serde::Serialize;
use serde_json::Value;

use super::LaneTarget;
use super::Receipt;

pub(super) const MAX_ROW_BYTES: usize = 1024 * 1024;

#[derive(Serialize)]
pub(super) struct EventFacts<'a> {
    kind: &'a str,
    thread_id: &'a str,
    turn_id: &'a str,
    operation_id: &'a str,
    data: &'a Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    unavailable_journal_lanes: Option<&'a [&'static str]>,
}

impl<'a> EventFacts<'a> {
    pub(super) fn new(
        kind: &'a str,
        [thread_id, turn_id, operation_id]: [&'a str; 3],
        data: &'a Value,
        unavailable_journal_lanes: &'a [&'static str],
    ) -> Self {
        Self {
            kind,
            thread_id,
            turn_id,
            operation_id,
            data,
            unavailable_journal_lanes: (!unavailable_journal_lanes.is_empty())
                .then_some(unavailable_journal_lanes),
        }
    }
}

#[derive(Serialize)]
struct RowOrder<'a> {
    version: u8,
    pid: u32,
    clock_id: &'static str,
    id: &'a str,
    seq: u64,
    journal_lane: &'static str,
    lane_seq: u64,
    // Keep the v1 file-order clock nondecreasing even when concurrent owning
    // boundaries reach serialization or admission out of occurrence order.
    at_ns: u64,
    occurred_at_ns: u64,
    #[serde(flatten)]
    segment: Option<Segment<'a>>,
}

#[derive(Serialize)]
pub(super) struct Segment<'a> {
    pub(super) journal_segment: u32,
    pub(super) previous_segment_last_id: Option<&'a str>,
}

// Exact JSON encoding, bounded before the serializer can grow the buffer or
// traverse additional data. The same limit also applies to the assembled row.
#[derive(Default)]
pub(super) struct RowBuffer {
    pub(super) bytes: Vec<u8>,
    pub(super) too_large: bool,
}

impl Write for RowBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let needed = self.bytes.len().saturating_add(bytes.len());
        if needed > MAX_ROW_BYTES {
            self.too_large = true;
            return Err(std::io::Error::other("observation row exceeds byte limit"));
        }
        if needed > self.bytes.capacity() {
            let target = needed.max(self.bytes.capacity().saturating_mul(2)).min(MAX_ROW_BYTES);
            self.bytes.reserve_exact(target - self.bytes.len());
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(super) struct PreparedRow {
    pub(super) buffer: RowBuffer,
    prefix_len: Option<usize>,
}

impl PreparedRow {
    pub(super) fn new(facts: &EventFacts<'_>) -> Option<Self> {
        let mut buffer = RowBuffer::default();
        let prefix_len = match serde_json::to_writer(&mut buffer, facts) {
            Ok(()) => {
                // Remove the closing brace so bounded order fields can be
                // appended as siblings without reencoding the payload.
                buffer.bytes.pop()?;
                buffer.bytes.push(b',');
                Some(buffer.bytes.len())
            }
            Err(_) if buffer.too_large => {
                buffer = RowBuffer::default();
                None
            }
            Err(_) => return None,
        };
        Some(Self { buffer, prefix_len })
    }

    pub(super) fn finish(
        &mut self,
        target: &LaneTarget<'_>,
        sequence: u64,
        receipt: &Receipt,
        lane_seq: u64,
        segment: Segment<'_>,
    ) -> Option<()> {
        let Some(prefix_len) = self.prefix_len else {
            self.buffer.too_large = true;
            return Some(());
        };
        self.buffer.bytes.truncate(prefix_len);
        self.buffer.too_large = false;
        let order = RowOrder {
            version: 1,
            pid: std::process::id(),
            clock_id: super::super::process_clock_domain_id(),
            id: &receipt.id,
            seq: sequence,
            journal_lane: target.name,
            lane_seq,
            at_ns: receipt.ordered_at_ns,
            occurred_at_ns: receipt.at_ns,
            segment: target.rollover.then_some(segment),
        };
        let fields = serde_json::to_vec(&order).ok()?;
        if self.buffer.write_all(&fields[1..]).is_err() && !self.buffer.too_large {
            return None;
        }
        Some(())
    }
}
