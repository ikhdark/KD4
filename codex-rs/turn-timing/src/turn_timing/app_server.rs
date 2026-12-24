//! Native accepted-tool lifecycle and model-stream receive evidence.
//! Neither captures frontend delivery, OS execution or RPC terminal emission.
use super::*;
use super::labels::TraceEvent;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::num::NonZeroU64;

const MAX_EVENTS: usize = 8192;
const MAX_PACKET_BYTES: usize = 2 * 1024 * 1024;
const MAX_TEXT_EVENTS: usize = 512;
const MAX_TEXT_BYTES_PER_BOUNDARY: usize = 4 * 1024 * 1024;
const TEXT_CONSUMER: &str = "kd4-harness-model-stream";

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum TextGap {
    ChunkCaptureLimit,
    UnboundChunkReceipt,
    StreamClosureUnobserved,
    ChunkDigestUnobserved,
    TraceEventLimit,
    NoNonemptyTextObserved,
    TraceByteLimit,
}

// Observed nonempty text at the two queue boundaries, independent of
// sampled identities and digests. Matching totals do not certify delivery.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
struct TextSummary {
    streams_started: u64,
    streams_closed: u64,
    last_stream_closed_at_ns: Option<u64>,
    produced_chunks: u64,
    received_chunks: u64,
    untagged_receipts: u64,
    produced_bytes: usize,
    received_bytes: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct TextDelivery {
    summary: TextSummary,
    stop_reason: Option<TextGap>,
    events: Vec<TextChunk>,
}

#[derive(Clone, Debug)]
struct TextChunk {
    row: Value,
    digest: Arc<OnceLock<String>>,
}

impl PartialEq for TextChunk {
    fn eq(&self, other: &Self) -> bool {
        self.row == other.row && Arc::ptr_eq(&self.digest, &other.digest)
    }
}

impl Eq for TextChunk {}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Capture {
    clock: Option<String>,
    capture_id: String,
    events: Vec<Value>,
    requested: BTreeSet<String>,
    returned: BTreeSet<String>,
    sequence: u64,
    dropped: u64,
    invalid: bool,
    started: bool,
    closed: Option<Arc<ClosedTrace>>,
    text_delivery: TextDelivery,
}

impl Capture {
    fn event(&mut self, at_ns: u128, kind: TraceEvent, call: Option<&str>) {
        if self.events.len() >= MAX_EVENTS || self.sequence == u64::MAX {
            self.dropped = self.dropped.saturating_add(1);
            return;
        }
        let at_ms = at_ns as f64 / 1e6;
        if !self.started
            || !at_ms.is_finite()
            || at_ms >= (1_u64 << 53) as f64
            || self
                .events
                .last()
                .and_then(|row| row["at_ms"].as_f64())
                .is_some_and(|previous| previous > at_ms)
        {
            self.invalid = true;
            return;
        }
        self.sequence += 1;
        let mut row = json!({"id":format!("{}:{}", self.capture_id, self.sequence),
            "seq":self.sequence, "at_ms":at_ms, "kind":kind});
        if let Some(call) = call {
            // Execution identities disambiguate wire call IDs reused by later
            // generations. No arguments, output bodies or filesystem paths.
            row["call_id"] = json!(call);
            if kind == TraceEvent::ToolRequested {
                row["human_wait"] = json!(false);
            }
        }
        self.events.push(row);
    }

    pub(super) fn start(&mut self, at_ns: u128, clock: Option<&str>) {
        if self.started {
            self.invalid = true;
            return;
        }
        self.clock = clock.map(str::to_owned);
        self.capture_id = uuid::Uuid::new_v4().to_string();
        self.started = true;
        self.event(at_ns, TraceEvent::TurnStarted, None);
    }

    pub(super) fn request(&mut self, execution: &str, at_ns: u128) {
        if self.closed.is_some() {
            return;
        } // Outside this closed capture window.
        if execution.is_empty() || execution.len() > 256 {
            self.invalid = true;
            return;
        }
        if self.requested.len() >= MAX_EVENTS {
            self.dropped = self.dropped.saturating_add(1);
            return;
        }
        if self.requested.insert(execution.to_owned()) {
            self.event(at_ns, TraceEvent::ToolRequested, Some(execution));
        }
    }

    pub(super) fn result(&mut self, execution: &str, at_ns: u128) {
        if self.closed.is_some() {
            return;
        }
        if !self.requested.contains(execution) {
            // An unbound result may be a capture/version/admission mismatch;
            // do not certify an exhaustive inventory from that observation.
            self.invalid = true;
            return;
        }
        if self.returned.insert(execution.to_owned()) {
            self.event(at_ns, TraceEvent::ToolResult, Some(execution));
        }
    }

    fn reserve_text_chunk(
        &mut self,
        received_tag: Option<NonZeroU64>,
        len: usize,
        at_ns: u128,
    ) -> Option<(NonZeroU64, Arc<OnceLock<String>>)> {
        if self.closed.is_some() {
            return None;
        }
        let received = received_tag.is_some();
        let totals = &mut self.text_delivery.summary;
        let (chunks, bytes) = if received {
            (&mut totals.received_chunks, &mut totals.received_bytes)
        } else {
            (&mut totals.produced_chunks, &mut totals.produced_bytes)
        };
        *chunks = chunks.saturating_add(1);
        *bytes = bytes.saturating_add(len);
        if self.text_delivery.stop_reason.is_some() {
            return None;
        }
        if self.text_delivery.events.len() >= MAX_TEXT_EVENTS
            || *bytes > MAX_TEXT_BYTES_PER_BOUNDARY
            || self.sequence >= u64::MAX - 2
        {
            self.text_delivery.stop_reason = Some(TextGap::ChunkCaptureLimit);
            return None;
        }
        self.sequence += 1;
        let tag = received_tag.or_else(|| NonZeroU64::new(self.sequence))?;
        let kind = if received { TraceEvent::ChunkReceived } else { TraceEvent::ChunkProduced };
        let mut event = json!({
            "id": format!("{}:{}", self.capture_id, self.sequence),
            "seq": self.sequence,
            "at_ms": at_ns as f64 / 1e6,
            "kind": kind,
            "chunk_id": tag.to_string(),
            "content_bytes": len,
        });
        if received {
            event["consumer_id"] = json!(TEXT_CONSUMER);
            event["boundary"] = json!("received");
            event["client_paused"] = json!(false);
            event["intentional_batch"] = json!(false);
        }
        let digest = Arc::new(OnceLock::new());
        self.text_delivery.events.push(TextChunk {
            row: event,
            digest: Arc::clone(&digest),
        });
        Some((tag, digest))
    }

    fn freeze(
        &mut self,
        at_ns: u128,
        (thread, turn): (&str, &str),
        outcome: &str,
        accepted: usize,
        ungated: bool,
        inventory_complete: bool,
    ) -> Option<Arc<ClosedTrace>> {
        if !self.started
            || self.clock.is_none()
            || thread.is_empty()
            || thread.len() > 256
            || turn.is_empty()
            || turn.len() > 256
        {
            return None;
        }
        // Retain observed endpoints even when the inventory is incomplete.
        // A cancelled/unclosed reader or capture limit cannot prove loss.
        let mut text_gaps = Vec::new();
        let text_summary = self.text_delivery.summary;
        if text_summary.streams_started != text_summary.streams_closed {
            text_gaps.push(TextGap::StreamClosureUnobserved);
        }
        text_gaps.extend(self.text_delivery.stop_reason);
        let mut delivery_events = std::mem::take(&mut self.text_delivery.events);
        let reserved_events = delivery_events.len();
        // Do not wait for a racing hasher, or certify its unpublished digest.
        delivery_events.retain(|event| event.digest.get().is_some());
        if delivery_events.len() != reserved_events {
            text_gaps.push(TextGap::ChunkDigestUnobserved);
        }
        let export_text = !delivery_events.is_empty()
            && self.events.len() + delivery_events.len() + 2 <= MAX_EVENTS;
        if !export_text && !delivery_events.is_empty() {
            text_gaps.push(TextGap::TraceEventLimit);
        }
        if text_summary.streams_started != 0 && delivery_events.is_empty() && text_gaps.is_empty() {
            text_gaps.push(TextGap::NoNonemptyTextObserved);
        }
        let complete_text = export_text && text_gaps.is_empty();
        let terminal_seq = self.sequence + u64::from(complete_text);
        if complete_text {
            self.sequence = terminal_seq;
        }
        self.event(at_ns, TraceEvent::TurnClosed, None);
        let complete = inventory_complete
            && !self.invalid
            && self.dropped == 0
            && self.requested.len() == accepted;
        let closed = Arc::new(ClosedTrace {
            frozen: StdMutex::new(Some(FrozenTrace {
                thread: thread.to_owned(),
                turn: turn.to_owned(),
                outcome: outcome.to_owned(),
                terminal_at_ns: at_ns,
                terminal_seq,
                accepted,
                ungated,
                inventory_complete,
                complete,
                clock: self.clock.clone(),
                capture_id: self.capture_id.clone(),
                invalid: self.invalid,
                dropped: self.dropped,
                requested: self.requested.len(),
                returned: self.returned.len(),
                events: std::mem::take(&mut self.events),
                delivery_events,
                export_text,
                complete_text,
                text_summary,
                text_gaps,
            })),
            packet: OnceLock::new(),
        });
        self.closed = Some(Arc::clone(&closed));
        Some(closed)
    }
}

// Snapshots share a sealed capture. Concurrent closers reuse its projection;
// neither projection nor a wait for it takes the central timing mutex.
#[derive(Debug)]
struct ClosedTrace {
    frozen: StdMutex<Option<FrozenTrace>>,
    packet: OnceLock<Option<Value>>,
}

impl PartialEq for ClosedTrace {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Eq for ClosedTrace {}

impl ClosedTrace {
    fn packet(&self) -> Option<Value> {
        self.packet
            .get_or_init(|| {
                let frozen = self.frozen.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()?;
                frozen.into_packet()
            })
            .clone()
    }
}

#[derive(Debug)]
struct FrozenTrace {
    thread: String,
    turn: String,
    outcome: String,
    terminal_at_ns: u128,
    terminal_seq: u64,
    accepted: usize,
    ungated: bool,
    inventory_complete: bool,
    complete: bool,
    clock: Option<String>,
    capture_id: String,
    invalid: bool,
    dropped: u64,
    requested: usize,
    returned: usize,
    events: Vec<Value>,
    delivery_events: Vec<TextChunk>,
    export_text: bool,
    complete_text: bool,
    text_summary: TextSummary,
    text_gaps: Vec<TextGap>,
}

impl FrozenTrace {
    fn into_packet(mut self) -> Option<Value> {
        for event in &mut self.events {
            event["turn_id"] = json!(self.turn);
        }
        let mut capabilities = vec!["AS-06"];
        // A per-call pending-human-gate inventory is not currently captured.
        // Omit the orphan check whenever this turn observed interactive waits.
        if self.ungated {
            capabilities.push("AS-05");
        }
        // Move the event array into the packet rather than cloning it.
        let events = Value::Array(self.events);
        let mut packet = json!({"version":1, "thread_id":self.thread, "complete":self.complete,
            "clock_id":self.clock, "sequence_domain":self.capture_id,
            "turn_inventory_complete":self.complete, "capabilities":capabilities, "events":null,
            "source":"kd4_native_accepted_tool_lifecycle",
            "call_identity_basis":"native_execution_id_not_reused_wire_call_id",
            "source_inventory_complete":self.inventory_complete,
            "accepted_native_call_count":self.accepted, "recorded_request_count":self.requested,
            "recorded_result_count":self.returned, "capture_invalid":self.invalid,
            "dropped_events":self.dropped});
        packet["events"] = events;
        let mut remaining = MAX_PACKET_BYTES - encoded_size(&packet, MAX_PACKET_BYTES)?;
        if self.complete && self.export_text {
            let mut delivery_events = Vec::with_capacity(self.delivery_events.len() + 1);
            for chunk in self.delivery_events {
                let mut event = chunk.row;
                event["content_sha256"] = json!(chunk.digest.get()?);
                event["turn_id"] = json!(self.turn);
                if event["kind"].as_str().and_then(TraceEvent::from_wire) == Some(TraceEvent::ChunkReceived) {
                    event["received_thread"] = json!(self.thread);
                }
                delivery_events.push(event);
            }
            if self.complete_text {
                delivery_events.push(json!({
                    "id": format!("{}:{}", self.capture_id, self.terminal_seq), "seq": self.terminal_seq,
                    "at_ms": self.terminal_at_ns as f64 / 1e6, "kind": TraceEvent::TurnTerminal.as_str(), "turn_id": self.turn,
                    "outcome": self.outcome,
                }));
            }
            let mut delivery_fields = serde_json::Map::new();
            delivery_fields.insert("chunk_inventory_complete".into(), json!(self.complete_text));
            delivery_fields.insert("chunk_delivery".into(), json!("at_most_once"));
            delivery_fields.insert("delivery_contract".into(), json!({
                "version": 1, "consumer_id": TEXT_CONSUMER, "consumer_kind": "client",
                "boundary": "received", "representation": "kd4-mapped-assistant-text-utf8-v1",
                "ordered": true, "inventory_complete": self.complete_text,
            }));
            // The base array is nonempty (turn_started). Moving the extra
            // values into it adds one comma per event; ordering is size-neutral.
            let expanded = encoded_size(&delivery_events, remaining + 1)
                .map(|size| size - 1)
                .and_then(|event_bytes| {
                    added_field_bytes(&delivery_fields, remaining - event_bytes)
                        .map(|field_bytes| event_bytes + field_bytes)
                });
            if let Some(bytes) = expanded {
                remaining -= bytes;
                let events = packet["events"].as_array_mut()?;
                events.append(&mut delivery_events);
                events.sort_unstable_by_key(|event| event["seq"].as_u64());
                packet.as_object_mut()?.append(&mut delivery_fields);
            } else {
                self.text_gaps.push(TextGap::TraceByteLimit);
            }
        }
        // Preserve the accepted-tool packet and any complete delivery
        // contract. A terminal freeze is not a stream-closure receipt.
        let mut fields = serde_json::Map::new();
        if !self.text_gaps.is_empty() {
            fields.insert("text_delivery_gaps".into(), json!(self.text_gaps));
        }
        let mut summary = json!(self.text_summary);
        summary["turn_terminal"] = json!({
            "at_ns": u64::try_from(self.terminal_at_ns).ok(), "outcome": self.outcome,
        });
        fields.insert("text_delivery_summary".into(), summary);
        if added_field_bytes(&fields, remaining).is_none() {
            fields.remove("text_delivery_summary");
            if fields.is_empty() || added_field_bytes(&fields, remaining).is_none() {
                return Some(packet);
            }
        }
        packet.as_object_mut()?.append(&mut fields);
        Some(packet)
    }
}

// An object fragment contributes its interior and a separator to a nonempty
// object. Use the same compact serializer as the exported Value, so escaping
// and floating-point representation count toward the exact budget.
fn added_field_bytes(fields: &serde_json::Map<String, Value>, remaining: usize) -> Option<usize> {
    encoded_size(fields, remaining + 1).map(|size| size - 1)
}

fn encoded_size(value: &impl serde::Serialize, limit: usize) -> Option<usize> {
    struct Budget(usize);
    impl std::io::Write for Budget {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.checked_sub(bytes.len())
                .ok_or_else(|| std::io::Error::other("native trace byte budget exceeded"))?;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut budget = Budget(limit);
    serde_json::to_writer(&mut budget, value).ok()?;
    Some(limit - budget.0)
}

impl TurnTimingState {
    pub fn begin_text_delivery_stream(&self) -> bool {
        let mut state = self.state();
        let capture = &mut state.measurements.app_server;
        if !capture.started || capture.closed.is_some() || capture.clock.is_none() {
            return false;
        }
        let started = &mut capture.text_delivery.summary.streams_started;
        *started = started.saturating_add(1);
        true
    }

    pub fn record_text_produced(&self, text: &str) -> Option<NonZeroU64> {
        self.record_text_boundary(None, text)
    }

    pub fn record_text_received(&self, tag: Option<NonZeroU64>, text: &str) {
        if tag.is_some() {
            self.record_text_boundary(tag, text);
        } else {
            // Missing queue identity is not an attributable receipt.
            let mut state = self.state();
            let capture = &mut state.measurements.app_server;
            if capture.closed.is_none() {
                let totals = &mut capture.text_delivery.summary;
                totals.received_chunks = totals.received_chunks.saturating_add(1);
                totals.received_bytes = totals.received_bytes.saturating_add(text.len());
                totals.untagged_receipts = totals.untagged_receipts.saturating_add(1);
                capture.text_delivery.stop_reason.get_or_insert(TextGap::UnboundChunkReceipt);
            }
        }
    }

    fn record_text_boundary(&self, tag: Option<NonZeroU64>, text: &str) -> Option<NonZeroU64> {
        let (tag, digest) = {
            let mut state = self.state();
            let at_ns = self.clock.sample().time.monotonic_ns;
            state.measurements.app_server.reserve_text_chunk(tag, text.len(), at_ns)?
        };
        // Each owner hashes the representation actually observed at its own
        // boundary; sharing the producer digest would mask receive corruption.
        let _ = digest.set(hex::encode(Sha256::digest(text.as_bytes())));
        Some(tag)
    }

    pub fn finish_text_delivery_stream(&self) {
        let mut state = self.state();
        let capture = &mut state.measurements.app_server;
        let totals = &mut capture.text_delivery.summary;
        if capture.closed.is_none() && totals.streams_closed < totals.streams_started {
            totals.streams_closed += 1;
            totals.last_stream_closed_at_ns = u64::try_from(self.clock.sample().time.monotonic_ns).ok();
        }
    }

    /// Close only the native accepted-tool observation window. This is NOT a
    /// server terminal-emission, cancel acknowledgment or client render receipt.
    pub fn close_native_app_server_trace(
        &self,
        thread: &str,
        turn: &str,
        outcome: &str,
    ) -> Option<Value> {
        let mut state = self.state();
        if let Some(closed) = state.measurements.app_server.closed.clone() {
            drop(state);
            return closed.packet();
        }
        let at_ns = self.clock.sample().time.monotonic_ns;
        let accepted = state.tool_closure.entries.len();
        let ungated = state.unions.interactive_wait_ns == 0;
        // Early suppression/admission failure can produce model-visible
        // responses without a native accepted execution. Do not claim an
        // exhaustive turn inventory when those source requests are unaccounted
        // for, or when the independent source-side request history was lost.
        let direct = state
            .tool_closure
            .entries
            .values()
            .filter(|entry| entry.identity.source == TurnTimingToolCallSource::Direct)
            .count() as u64;
        let emitted = state
            .model_requests
            .iter()
            .map(|request| u64::from(request.model_emitted_tool_call_count))
            .sum::<u64>();
        let inventory_complete = !state.model_request_history_truncated
            && state.counters.saturation_count == 0
            && state.counters.clock_regression_count == 0
            && state.counters.invalid_transition_count == 0
            && state
                .model_requests
                .iter()
                .all(|request| request.model_emitted_tool_call_count != u32::MAX)
            && emitted == direct;
        let closed = state.measurements.app_server.freeze(
            at_ns,
            (thread, turn),
            outcome,
            accepted,
            ungated,
            inventory_complete,
        );
        drop(state);
        closed?.packet()
    }
}
