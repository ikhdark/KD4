//! Socket arrival windows of admitted response events, before local delivery queues.

use crate::responses::ResponseEvent;
use codex_protocol::models::ResponseItem;
use codex_protocol::timing::process_monotonic_ns_at;
use serde::Serialize;
use std::sync::Arc;
use std::sync::Mutex;
use tokio::time::Instant;

pub const STREAM_STALL_US: u64 = 1_000_000;
const BURST_GAP_US: u64 = 1_000;
const GAP_MIN_US: [u64; 6] = [0, BURST_GAP_US, 10_000, 100_000, STREAM_STALL_US, 5_000_000];
const BURST_MIN_FRAMES: [u64; 6] = [1, 2, 4, 8, 16, 32];
/// The socket interpreter is the only writer. The relay can snapshot admitted
/// arrivals on cancellation without waiting for the socket task to exit.
#[derive(Clone, Debug, Default)]
pub struct ResponseIngressTracker(Arc<Mutex<ResponseIngress>>);

impl ResponseIngressTracker {
    pub(super) fn update(&self) -> std::sync::MutexGuard<'_, ResponseIngress> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn snapshot(&self) -> ResponseIngress {
        self.update().clone()
    }
}

/// All timestamps are microseconds in the process clock domain, not offsets
/// from the request. Item boundaries include opaque reasoning; neither items
/// nor delta frames identify individual tokens or provider execution times.
#[derive(Clone, Debug, Default, Serialize)]
pub struct ResponseIngress {
    buckets: Buckets,
    created: Option<u64>,
    first_item_added: Option<u64>,
    last_item_done: Option<u64>,
    first_reasoning_added: Option<u64>,
    last_reasoning_done: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<DeltaWindow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_input: Option<DeltaWindow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_content: Option<DeltaWindow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_summary: Option<DeltaWindow>,
    completed: Option<u64>,
    pub(super) unattributed_timing_frames: u64,
}

// Inclusive lower bounds shared across channels, including the open burst.
#[derive(Clone, Debug, Serialize)]
struct Buckets {
    gap_min_us: &'static [u64],
    burst_min_frames: &'static [u64],
    burst_gap_below_us: u64,
}

impl Default for Buckets {
    fn default() -> Self {
        Self {
            gap_min_us: &GAP_MIN_US,
            burst_min_frames: &BURST_MIN_FRAMES,
            burst_gap_below_us: BURST_GAP_US,
        }
    }
}

/// Consecutive nonempty deltas of this channel, including across item
/// boundaries. Gaps can include activity on other channels, not just silence.
#[derive(Clone, Debug, Default, Serialize)]
struct DeltaWindow {
    first: u64,
    last: u64,
    frames: u64,
    max_gap_us: Option<u64>,
    gap_counts: [u64; GAP_MIN_US.len()],
    burst_counts: [u64; BURST_MIN_FRAMES.len()],
    max_burst_frames: u64,
    last_burst_frames: u64,
}

impl ResponseIngress {
    pub fn has_arrivals(&self) -> bool {
        self.created.is_some() || self.first_item_added.is_some() || self.last_item_done.is_some()
            || self.completed.is_some() || self.text.is_some() || self.tool_input.is_some()
            || self.reasoning_content.is_some() || self.reasoning_summary.is_some()
    }

    pub(super) fn record(&mut self, event: &ResponseEvent, received_at: Instant) {
        let Some(at) = process_monotonic_ns_at(received_at.into_std())
            .and_then(|ns| u64::try_from(ns / 1_000).ok())
        else {
            return;
        };
        match event {
            ResponseEvent::Created { .. } => self.created = Some(at),
            ResponseEvent::OutputItemAdded(item) => {
                self.first_item_added.get_or_insert(at);
                if matches!(item, ResponseItem::Reasoning { .. }) {
                    self.first_reasoning_added.get_or_insert(at);
                }
            }
            ResponseEvent::OutputItemDone(item) => {
                self.last_item_done = Some(at);
                if matches!(item, ResponseItem::Reasoning { .. }) {
                    self.last_reasoning_done = Some(at);
                }
            }
            ResponseEvent::Completed { .. } => self.completed = Some(at),
            ResponseEvent::OutputTextDelta(delta) => record_delta(&mut self.text, delta, at),
            ResponseEvent::ToolCallInputDelta { delta, .. } => {
                record_delta(&mut self.tool_input, delta, at);
            }
            ResponseEvent::ReasoningContentDelta { delta, .. } => {
                record_delta(&mut self.reasoning_content, delta, at);
            }
            ResponseEvent::ReasoningSummaryDelta { delta, .. } => {
                record_delta(&mut self.reasoning_summary, delta, at);
            }
            _ => {}
        }
    }
}

fn record_delta(window: &mut Option<DeltaWindow>, delta: &str, at: u64) {
    if delta.is_empty() {
        return;
    }
    let window = window.get_or_insert_with(|| DeltaWindow {
        first: at,
        ..Default::default()
    });
    if window.frames != 0 {
        let gap = at.saturating_sub(window.last);
        window.max_gap_us = Some(window.max_gap_us.unwrap_or_default().max(gap));
        let bucket = GAP_MIN_US.partition_point(|&min| min <= gap) - 1;
        window.gap_counts[bucket] = window.gap_counts[bucket].saturating_add(1);
        if gap >= BURST_GAP_US {
            window.last_burst_frames = 0;
        }
    }
    // Count a burst immediately; move its count as it grows. A partial
    // snapshot thus contains every frame, even without another gap or EOF.
    window.last_burst_frames = window.last_burst_frames.saturating_add(1);
    window.max_burst_frames = window.max_burst_frames.max(window.last_burst_frames);
    if let Ok(bucket) = BURST_MIN_FRAMES.binary_search(&window.last_burst_frames) {
        if bucket > 0 {
            window.burst_counts[bucket - 1] -= 1;
        }
        window.burst_counts[bucket] = window.burst_counts[bucket].saturating_add(1);
    }
    window.last = at;
    window.frames = window.frames.saturating_add(1);
}
