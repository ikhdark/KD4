//! Bounded ingress for the native overflow journal. Sequence slots are
//! reserved under turn state, then filled after its guard drops. The writer
//! encodes and persists those slots in order on bounded blocking workers.
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use codex_protocol::protocol::{
    NextSampleBlockReason, ToolExecutionId, ToolLifecycleContext, ToolLifecycleTimerWait,
    TokenUsage, TurnTimingProviderTokenUsage, TurnTimingToolCall, TurnTimingToolLifecycleEvent,
};
use codex_protocol::timing::{ResponseQueueTiming, TurnTimingBlockingInterval, TurnTimingDependencyEdge};
use codex_tool_artifacts::capture::RawOutputArtifactTask;
use codex_tool_artifacts::{RawOutputArtifact, ToolOutputArtifactId};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::runtime::Handle;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot, watch};

use super::{ModelRequestTiming, PROCESS_WAIT_ATTRIBUTION_SEALED, TurnTimingState, TurnTimingStateInner};

const MAX_PENDING_RECORDS: usize = 1024;
const MAX_PENDING_RAW_BYTES: usize = 8 * 1024 * 1024;
// Only the blocking writer encodes, with one bounded JSONL buffer at a time.
const MAX_ENCODED_RECORD_BYTES: usize = 8 * 1024 * 1024;
const MAX_WRITE_BATCH_RECORDS: usize = 32;
const TERMINAL_OBSERVATION: Duration = Duration::from_millis(100);
// Limit concurrent encoding and disk work, not the number of live or idle archives.
static WRITER_SLOTS: Semaphore = Semaphore::const_new(16);

#[derive(Clone, Copy, Debug)]
enum ArchiveFamily {
    Tool,
    Model,
}

impl ArchiveFamily {
    fn format(self) -> &'static str {
        match self {
            Self::Tool => "turn-timing-overflow-jsonl-v1",
            Self::Model => "turn-timing-model-overflow-jsonl-v1",
        }
    }
}

#[derive(Debug)]
pub(super) struct Archive {
    family: ArchiveFamily,
    home: PathBuf,
    thread_id: String,
    turn_id: String,
    runtime: Option<Handle>,
    ingress: Mutex<Ingress>,
}

#[derive(Debug, Default)]
enum Ingress {
    #[default]
    Dormant,
    Unavailable(&'static str),
    Active {
        sender: Option<CloseIngress>,
        shared: Arc<ArchiveShared>,
        progress: watch::Receiver<WriterProgress>,
    },
}

// Either ending turn custody or cancelling the supervisor closes ingress.
#[derive(Debug)]
struct CloseIngress(async_channel::Sender<PendingRecord>);

impl Drop for CloseIngress {
    fn drop(&mut self) {
        self.0.close();
    }
}

#[derive(Debug)]
struct ArchiveShared {
    records: Arc<Semaphore>,
    raw_bytes: Arc<Semaphore>,
    sealed_expected: AtomicU64,
    ingress_missing: AtomicU64,
    retention_exhausted: AtomicBool,
    retention_omitted: AtomicU64,
}

#[derive(Debug, Clone)]
enum WriterProgress {
    Pending(ToolOutputArtifactId),
    Finished(Value),
}

#[derive(Debug)]
struct PendingRecord {
    ready: oneshot::Receiver<RawRecord>,
    _slot: OwnedSemaphorePermit,
}

#[derive(Debug)]
struct RawRecord {
    sequence: u64,
    event: ArchiveEvent,
    _bytes: OwnedSemaphorePermit,
}

struct Reservation {
    shared: Arc<ArchiveShared>,
    sequence: u64,
    fill: Option<oneshot::Sender<RawRecord>>,
}

/// Declare before taking the turn-state guard so this producer drops later.
/// Drop only transfers charged records into their already reserved slots.
#[derive(Default)]
pub(super) struct ArchiveProducer {
    pending: Vec<(Reservation, RawRecord)>,
}

impl Drop for ArchiveProducer {
    fn drop(&mut self) {
        for (reservation, record) in self.pending.drain(..) {
            reservation.fill(record);
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum ArchiveEvent {
    Dependency { edge: TurnTimingDependencyEdge },
    ToolCall {
        call: TurnTimingToolCall,
        #[serde(skip_serializing_if = "Option::is_none")]
        relay_delivered_at_ns: Option<u64>,
        #[serde(skip_serializing_if = "is_zero")]
        handler_lifecycle_events_omitted_count: u32,
    },
    Lifecycle {
        execution_id: ToolExecutionId,
        call_id: String,
        lifecycle_events: Vec<TurnTimingToolLifecycleEvent>,
        timer_waits: Vec<ToolLifecycleTimerWait>,
        retry_count: u32,
        reentry_count: u32,
        timer_waits_omitted_count: u32,
        #[serde(skip_serializing_if = "is_zero")]
        handler_lifecycle_events_omitted_count: u32,
        output_collected_at_ms: Option<u64>,
        first_poll_to_output_collected_ms: Option<u64>,
        first_poll_to_output_collected_ns: Option<u64>,
        process_alive_at_delivery: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        relay_delivered_at_ns: Option<u64>,
        spawn_to_exit_ns: Option<u64>,
        exit_to_delivery_ns: Option<u64>,
        spawn_to_delivery_ns: Option<u64>,
    },
    SampleBlockReason { reason: NextSampleBlockReason },
    TimerWait { wait: ToolLifecycleTimerWait },
    ModelVisible { execution_id: Option<ToolExecutionId>, at_ms: Option<u64> },
    ProcessExit {
        execution_id: ToolExecutionId,
        event: Option<TurnTimingToolLifecycleEvent>,
        spawn_to_exit_ms: Option<u64>,
        spawn_to_exit_ns: Option<u64>,
    },
    ModelResumed { at_ms: u64, context: ToolLifecycleContext, generation_id: String, dispatch_scoped: bool },
    ReadyToDispatch { duration_ns: u64 },
    BlockingInterval { interval: TurnTimingBlockingInterval },
    ModelRequest { request: ArchivedRequest },
    ModelPhysicalAttempt { attempt: ArchivedPhysicalAttempt },
    ModelTransportObservation { observation_kind: &'static str, observation: Value },
    ModelAttemptDispatch {
        sampling_request_id: String,
        physical_attempt_id: String,
        at_ms: u64,
        recovery_induced: bool,
    },
    ModelAttemptOutcome {
        physical_attempt_id: String,
        at_ms: u64,
        outcome: &'static str,
        native_actionable_output_observed: bool,
        usage: Option<TokenUsage>,
    },
    ModelAttemptUsage {
        sampling_request_id: String,
        physical_attempt_id: String,
        usage: TokenUsage,
    },
    ModelAttemptStream {
        sampling_request_id: String,
        physical_attempt_id: String,
        first_token_ms: Option<u64>,
        stream_delivery: Option<String>,
    },
}

#[derive(Debug, Serialize)]
pub(super) struct ArchivedPhysicalAttempt {
    pub sampling_request_id: String,
    pub physical_attempt_id: String,
    pub was_dispatched: bool,
    pub response_created: bool,
    pub request_sha256: Option<String>,
    pub section_sha256: Option<BTreeMap<String, String>>,
    pub response_id: Option<String>,
    pub response_queue_timing: Option<BTreeMap<String, ResponseQueueTiming>>,
    pub stream_delivery: Option<String>,
    pub provider_token_usage: Option<TurnTimingProviderTokenUsage>,
}

#[derive(Debug)]
pub(super) struct ArchivedRequest {
    request: ModelRequestTiming,
    cache_comparison_key: Option<String>,
}

impl ArchivedRequest {
    pub(super) fn new(request: ModelRequestTiming, cache_comparison_key: Option<&str>) -> Self {
        Self { request, cache_comparison_key: cache_comparison_key.map(str::to_owned) }
    }

    fn heap_bytes(&self) -> usize {
        let request = &self.request;
        let categories_bytes = request.request_token_categories.as_ref().map_or(0, |categories| {
            string_map_bytes(&categories.prompt_section_sha256).saturating_add(
                vector_with_heap_bytes(&categories.fixed_prefix_changed_categories, String::capacity),
            )
        });
        [
            size_of::<super::ModelRequestTimingFields>(),
            string_bytes(&self.cache_comparison_key),
            string_bytes(&request.logical_context_sha256),
            string_bytes(&request.relevant_state_fingerprint),
            string_bytes(&request.failure_fingerprint),
            string_bytes(&request.sampling_request_id),
            string_bytes(&request.estimator_model),
            string_bytes(&request.diagnostics_owner_attempt_id),
            string_bytes(&request.structured_action_fingerprint),
            string_bytes(&request.token_usage_physical_attempt_id),
            string_bytes(&request.prompt_cache_key_fingerprint),
            request.ready_to_dispatch_span_ns.as_ref().map_or(0, |(name, _, _)| name.capacity()),
            vector_with_heap_bytes(&request.physical_attempt_ids, String::capacity),
            vector_bytes(&request.progress_kinds),
            set_string_bytes(&request.dispatched_attempt_ids),
            set_string_bytes(&request.retry_source_response_created_ids),
            string_map_bytes(&request.stream_delivery_by_attempt),
            string_map_bytes(&request.request_sha256_by_attempt),
            string_map_bytes(&request.response_id_by_attempt),
            map_bytes(&request.request_section_sha256_by_attempt, string_map_bytes),
            map_bytes(&request.response_queue_timing_by_attempt, |stages| map_bytes(stages, |_| 0)),
            map_bytes(&request.token_usage_by_attempt, |_| 0),
            categories_bytes,
        ].into_iter().fold(0, usize::saturating_add)
    }
}

impl Serialize for ArchivedRequest {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Use the canonical request projection on the blocking writer. Do not
        // clone/encode nested maps on the live path that evicts the row.
        let mut saturated_fields = 0;
        let row = self.request.protocol_model_request(self.cache_comparison_key.as_deref(), &mut saturated_fields);
        #[derive(Serialize)]
        struct Record<'a> {
            timing: codex_protocol::protocol::TurnTimingModelRequest,
            saturated_fields: u32,
            logical_request_sequence: u64,
            generation_owner: bool,
            final_answer_emitted: bool,
            failure_fingerprint: Option<&'a str>,
            structured_action_fingerprint: Option<&'a str>,
            dispatched_attempt_ids: &'a BTreeSet<String>,
        }
        Record {
            timing: row,
            saturated_fields,
            logical_request_sequence: self.request.logical_request_sequence,
            generation_owner: self.request.generation_owner,
            final_answer_emitted: self.request.final_answer_emitted,
            failure_fingerprint: self.request.failure_fingerprint.as_deref(),
            structured_action_fingerprint: self.request.structured_action_fingerprint.as_deref(),
            dispatched_attempt_ids: &self.request.dispatched_attempt_ids,
        }.serialize(serializer)
    }
}

fn map_bytes<V>(map: &BTreeMap<String, V>, heap: impl Fn(&V) -> usize) -> usize {
    // Charge tree node overhead conservatively as well as owned string buffers.
    let row = size_of::<(String, V)>().saturating_mul(4);
    let mut size = row.saturating_mul(map.len());
    for (key, value) in map {
        if size > MAX_PENDING_RAW_BYTES { break; }
        size = size.saturating_add(key.capacity()).saturating_add(heap(value));
    }
    size
}

fn string_map_bytes(map: &BTreeMap<String, String>) -> usize {
    map_bytes(map, String::capacity)
}

fn set_string_bytes(set: &BTreeSet<String>) -> usize {
    let mut size = size_of::<String>().saturating_mul(4).saturating_mul(set.len());
    for value in set {
        if size > MAX_PENDING_RAW_BYTES { break; }
        size = size.saturating_add(value.capacity());
    }
    size
}

fn value_heap_bytes(value: &Value, depth: u8) -> usize {
    if depth == 32 {
        return MAX_PENDING_RAW_BYTES.saturating_add(1);
    }
    match value {
        Value::String(value) => value.capacity(),
        Value::Array(values) => {
            let mut bytes = vector_bytes(values);
            for value in values {
                if bytes > MAX_PENDING_RAW_BYTES { break; }
                bytes = bytes.saturating_add(value_heap_bytes(value, depth + 1));
            }
            bytes
        }
        Value::Object(values) => {
            let mut bytes = size_of::<(String, Value)>().saturating_mul(4).saturating_mul(values.len());
            for (name, value) in values {
                if bytes > MAX_PENDING_RAW_BYTES { break; }
                bytes = bytes.saturating_add(name.capacity())
                    .saturating_add(value_heap_bytes(value, depth + 1));
            }
            bytes
        }
        _ => 0,
    }
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

fn string_bytes(value: &Option<String>) -> usize {
    value.as_ref().map_or(0, String::capacity)
}

fn vector_bytes<T>(values: &Vec<T>) -> usize {
    values.capacity().saturating_mul(size_of::<T>())
}

fn vector_with_heap_bytes<T>(values: &Vec<T>, heap_bytes: impl Fn(&T) -> usize) -> usize {
    let mut total = vector_bytes(values);
    for value in values {
        if total > MAX_PENDING_RAW_BYTES {
            break;
        }
        total = total.saturating_add(heap_bytes(value));
    }
    total
}

fn timer_wait_bytes(waits: &Vec<ToolLifecycleTimerWait>) -> usize {
    vector_with_heap_bytes(waits, |wait| wait.wait_kind.capacity())
}

impl ArchiveEvent {
    // Count owned backing allocations, including spare capacity. The slot
    // budget separately bounds the channel and reservation bookkeeping.
    fn heap_bytes(&self) -> usize {
        match self {
            Self::Dependency { edge } => edge
                .dependent
                .capacity()
                .saturating_add(edge.prerequisite.capacity())
                .saturating_add(edge.relation.capacity()),
            Self::ToolCall { call, .. } => {
                let git_dependencies = &call.workspace_evidence_before_timed_out_git_dependencies;
                [
                    call.call_id.capacity(),
                    call.tool_name.capacity(),
                    call.execution_id.0.capacity(),
                    call.sampling_generation_id.0.capacity(),
                    string_bytes(&call.parent_call_id),
                    string_bytes(&call.parent_cell_id),
                    string_bytes(&call.runtime_tool_call_id),
                    string_bytes(&call.outcome),
                    vector_bytes(&call.lifecycle_events),
                    timer_wait_bytes(&call.timer_waits),
                    vector_with_heap_bytes(git_dependencies, String::capacity),
                ]
                .into_iter()
                .fold(0, usize::saturating_add)
            }
            Self::Lifecycle {
                execution_id,
                call_id,
                lifecycle_events,
                timer_waits,
                ..
            } => execution_id
                .0
                .capacity()
                .saturating_add(call_id.capacity())
                .saturating_add(vector_bytes(lifecycle_events))
                .saturating_add(timer_wait_bytes(timer_waits)),
            Self::TimerWait { wait } => wait.wait_kind.capacity(),
            Self::ModelVisible { execution_id, .. } => {
                execution_id.as_ref().map_or(0, |id| id.0.capacity())
            }
            Self::ProcessExit { execution_id, .. } => execution_id.0.capacity(),
            Self::ModelResumed { generation_id, .. } => generation_id.capacity(),
            Self::BlockingInterval { interval } => interval
                .dependent
                .capacity()
                .saturating_add(interval.prerequisite.capacity()),
            Self::SampleBlockReason { .. } | Self::ReadyToDispatch { .. } => 0,
            Self::ModelRequest { request } => request.heap_bytes(),
            Self::ModelTransportObservation { observation, .. } => value_heap_bytes(observation, 0),
            Self::ModelPhysicalAttempt { attempt } => [
                attempt.sampling_request_id.capacity(),
                attempt.physical_attempt_id.capacity(),
                string_bytes(&attempt.request_sha256),
                string_bytes(&attempt.response_id),
                string_bytes(&attempt.stream_delivery),
                attempt.section_sha256.as_ref().map_or(0, string_map_bytes),
                attempt.response_queue_timing.as_ref().map_or(0, |stages| map_bytes(stages, |_| 0)),
            ].into_iter().fold(0, usize::saturating_add),
            Self::ModelAttemptDispatch { sampling_request_id, physical_attempt_id, .. }
            | Self::ModelAttemptUsage { sampling_request_id, physical_attempt_id, .. } =>
                sampling_request_id.capacity().saturating_add(physical_attempt_id.capacity()),
            Self::ModelAttemptOutcome { physical_attempt_id, .. } => physical_attempt_id.capacity(),
            Self::ModelAttemptStream { sampling_request_id, physical_attempt_id, stream_delivery, .. } =>
                sampling_request_id.capacity().saturating_add(physical_attempt_id.capacity())
                    .saturating_add(string_bytes(stream_delivery)),
        }
    }
}

#[derive(Serialize)]
struct JournalLine<'a> {
    schema_version: u8,
    sequence: u64,
    thread_id: &'a str,
    turn_id: &'a str,
    event: ArchiveEvent,
}

struct BoundedLine {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for BoundedLine {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit.saturating_sub(self.bytes.len()) {
            return Err(io::Error::other("overflow journal record exceeds ingress byte budget"));
        }
        let len = self.bytes.len() + bytes.len();
        if len > self.bytes.capacity() {
            let capacity = len
                .max(self.bytes.capacity().saturating_mul(2))
                .max(64)
                .min(self.limit);
            self.bytes
                .try_reserve_exact(capacity - self.bytes.len())
                .map_err(io::Error::other)?;
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Archive {
    fn start(&self) -> Ingress {
        let Some(runtime) = self.runtime.clone().or_else(|| Handle::try_current().ok()) else {
            return Ingress::Unavailable("archive writer runtime unavailable");
        };
        let (sender, receiver) = async_channel::bounded(MAX_PENDING_RECORDS);
        let abort_ingress = CloseIngress(sender.clone());
        let id = ToolOutputArtifactId::new();
        let (progress_tx, progress) = watch::channel(WriterProgress::Pending(id));
        let shared = Arc::new(ArchiveShared {
            records: Arc::new(Semaphore::new(MAX_PENDING_RECORDS)),
            raw_bytes: Arc::new(Semaphore::new(MAX_PENDING_RAW_BYTES)),
            sealed_expected: AtomicU64::new(0),
            ingress_missing: AtomicU64::new(0),
            retention_exhausted: AtomicBool::new(false),
            retention_omitted: AtomicU64::new(0),
        });
        let writer_shared = Arc::clone(&shared);
        let home = self.home.clone();
        let thread_id = self.thread_id.clone();
        let turn_id = self.turn_id.clone();
        let family = self.family;
        runtime.spawn(async move {
            let _abort_ingress = abort_ingress;
            let writer = Writer::new(&home, thread_id, turn_id, family, writer_shared, progress_tx, id);
            if let Err(error) = run_writer(writer, receiver).await {
                tracing::warn!(%error, "overflow journal writer failed");
            }
        });
        Ingress::Active {
            sender: Some(CloseIngress(sender)),
            shared,
            progress,
        }
    }

    fn reserve(&self, sequence: u64) -> Option<Reservation> {
        let mut ingress = self.ingress.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if matches!(*ingress, Ingress::Dormant) {
            *ingress = self.start();
        }
        let Ingress::Active { sender: Some(sender), shared, .. } = &*ingress else {
            return None;
        };
        if shared.retention_exhausted.load(Ordering::Acquire) {
            shared.retention_omitted.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        if shared.raw_bytes.available_permits() == 0 {
            shared.ingress_missing.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let Ok(slot) = Arc::clone(&shared.records).try_acquire_owned() else {
            shared.ingress_missing.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        let (fill, ready) = oneshot::channel();
        if sender.0.try_send(PendingRecord { ready, _slot: slot }).is_err() {
            shared.ingress_missing.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        Some(Reservation {
            shared: Arc::clone(shared),
            sequence,
            fill: Some(fill),
        })
    }

    fn seal(
        &self,
        expected: u64,
    ) -> Result<(watch::Receiver<WriterProgress>, Arc<ArchiveShared>), &'static str> {
        let mut ingress = self.ingress.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        match &mut *ingress {
            Ingress::Active { sender, shared, progress } => {
                // The same turn guard orders reservations and this seal.
                // Queued slots survive closing ingress and can still be filled.
                if let Some(sender) = sender.take() {
                    shared.sealed_expected.store(expected, Ordering::Release);
                    drop(sender);
                }
                Ok((progress.clone(), Arc::clone(shared)))
            }
            Ingress::Unavailable(reason) => Err(*reason),
            Ingress::Dormant => Err("archive writer was not started"),
        }
    }
}

impl Reservation {
    fn charge(&self, event: ArchiveEvent) -> Option<RawRecord> {
        let size = size_of::<RawRecord>().saturating_add(event.heap_bytes());
        if size > MAX_PENDING_RAW_BYTES {
            return None;
        }
        let bytes = Arc::clone(&self.shared.raw_bytes)
            .try_acquire_many_owned(u32::try_from(size).ok()?)
            .ok()?;
        Some(RawRecord { sequence: self.sequence, event, _bytes: bytes })
    }

    fn fill(mut self, record: RawRecord) {
        if let Some(fill) = self.fill.take()
            && fill.send(record).is_err()
        {
            self.shared.ingress_missing.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if self.fill.is_some() {
            // The writer observes the dropped one-shot as an absent record.
            self.shared.ingress_missing.fetch_add(1, Ordering::Relaxed);
        }
    }
}

struct Writer {
    family: ArchiveFamily,
    artifact: Arc<tokio::sync::Mutex<RawOutputArtifact>>,
    task: Option<RawOutputArtifactTask>,
    thread_id: String,
    turn_id: String,
    shared: Arc<ArchiveShared>,
    progress: watch::Sender<WriterProgress>,
    received: u64,
    retained: u64,
    bytes: u64,
    digest: Sha256,
}

impl Writer {
    fn new(
        home: &Path,
        thread_id: String,
        turn_id: String,
        family: ArchiveFamily,
        shared: Arc<ArchiveShared>,
        progress: watch::Sender<WriterProgress>,
        id: ToolOutputArtifactId,
    ) -> Self {
        let artifact = Arc::new(tokio::sync::Mutex::new(RawOutputArtifact::pending(home, &thread_id)));
        let task = RawOutputArtifactTask::spawn_pending_with_id(Arc::clone(&artifact), Default::default(), id);
        Self {
            family, artifact, task, thread_id, turn_id, shared, progress,
            received: 0, retained: 0, bytes: 0, digest: Sha256::new(),
        }
    }

    fn encode_line(&self, sequence: u64, event: ArchiveEvent) -> Option<Vec<u8>> {
        let event = JournalLine {
            schema_version: 1,
            sequence,
            thread_id: &self.thread_id,
            turn_id: &self.turn_id,
            event,
        };
        let mut line = BoundedLine { bytes: Vec::new(), limit: MAX_ENCODED_RECORD_BYTES };
        serde_json::to_writer(&mut line, &event).ok()?;
        line.write_all(b"\n").ok()?;
        Some(line.bytes)
    }

    fn write(&mut self, RawRecord { sequence, event, _bytes }: RawRecord) {
        if self.shared.retention_exhausted.load(Ordering::Acquire) {
            self.shared.retention_omitted.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let Some(line) = self.encode_line(sequence, event) else {
            self.shared.ingress_missing.fetch_add(1, Ordering::Relaxed);
            return;
        };
        self.received = self.received.saturating_add(1);
        let total = self.bytes.saturating_add(line.len() as u64);
        let limit = codex_tool_artifacts::MAX_COMMAND_LOG_BYTES;
        // Retain whole JSONL records and one stable prefix at the ceiling.
        if total > limit {
            self.shared.retention_exhausted.store(true, Ordering::Release);
            self.shared.retention_omitted.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if total == limit {
            self.shared.retention_exhausted.store(true, Ordering::Release);
        }
        if let Some(task) = self.task.as_mut() {
            task.write_chunk(&line);
        }
        self.retained = self.retained.saturating_add(1);
        self.bytes = total;
        self.digest.update(&line);
    }

    fn finish(mut self) {
        let expected = self.shared.sealed_expected.load(Ordering::Acquire);
        let retention_omitted = self.shared.retention_omitted.load(Ordering::Acquire);
        let ingress_missing = expected.saturating_sub(self.retained).saturating_sub(retention_omitted);
        if let Some(mut task) = self.task.take() {
            if expected == 0 || self.retained != expected || retention_omitted != 0 {
                task.mark_output_gap();
            }
            task.finish_blocking();
        }
        let reference = RawOutputArtifact::output_reference(Some(&*self.artifact.blocking_lock()));
        let mut receipt = json!({
            "schema_version": 1, "format": self.family.format(),
            "artifact_id": reference.get("artifact_id"),
            "owner_thread_id": self.thread_id, "turn_id": self.turn_id,
            "bytes": reference.get("retained_bytes"),
            "expected_records": expected, "received_records": self.received,
            "complete": expected != 0 && self.retained == expected
                && reference.get("capture_complete") == Some(&Value::Bool(true)),
            "output_reference": reference,
            "ordering": "sequence; disk order may differ",
        });
        if reference["retrieval_availability"] == "available"
            && reference["retained_bytes"].as_u64() == Some(self.bytes)
        {
            receipt["sha256"] = hex::encode(self.digest.finalize()).into();
        }
        if expected != 0 && self.retained != expected {
            receipt["missing_records"] = expected.saturating_sub(self.retained).into();
        }
        if ingress_missing != 0 {
            receipt["ingress_missing_records"] = ingress_missing.into();
        }
        if retention_omitted != 0 {
            receipt["retention_omitted_records"] = retention_omitted.into();
        }
        if let Some(reason) = if expected == 0 {
            Some("archive owner ended before terminal seal")
        } else if ingress_missing != 0 {
            Some("archive ingress lost reserved records")
        } else if retention_omitted != 0 {
            Some("journal reached its size limit; later records were not retained")
        } else if receipt["complete"] != true {
            Some("archive sink did not retain a complete journal")
        } else {
            None
        } {
            receipt["reason"] = reason.into();
        }
        self.progress.send_replace(WriterProgress::Finished(receipt));
    }
}

async fn run_writer(
    mut writer: Writer,
    receiver: async_channel::Receiver<PendingRecord>,
) -> Result<(), tokio::task::JoinError> {
    let mut next: Option<PendingRecord> = None;
    loop {
        let head = match next.take() {
            Some(next) => next,
            None => match receiver.recv().await {
                Ok(next) => next,
                Err(_) => break,
            },
        };
        let PendingRecord { ready, _slot } = head;
        let Ok(record) = ready.await else { continue; };
        let mut batch = vec![(record, _slot)];
        // Do not wait for an unfilled slot while holding a worker or delay
        // ready earlier records. Stash the first unfilled slot for the next pass.
        while batch.len() < MAX_WRITE_BATCH_RECORDS {
            let Ok(mut pending) = receiver.try_recv() else { break; };
            match pending.ready.try_recv() {
                Ok(record) => batch.push((record, pending._slot)),
                Err(oneshot::error::TryRecvError::Closed) => {}
                Err(oneshot::error::TryRecvError::Empty) => {
                    next = Some(pending);
                    break;
                }
            }
        }
        let writer_slot = WRITER_SLOTS
            .acquire()
            .await
            .expect("static writer semaphore is never closed");
        writer = tokio::task::spawn_blocking(move || {
            let _writer_slot = writer_slot;
            for (record, _slot) in batch {
                writer.write(record);
            }
            writer
        })
        .await?;
    }
    let writer_slot = WRITER_SLOTS
        .acquire()
        .await
        .expect("static writer semaphore is never closed");
    tokio::task::spawn_blocking(move || {
        let _writer_slot = writer_slot;
        writer.finish();
    })
    .await
}

impl TurnTimingStateInner {
    pub(super) fn archive_record(
        &mut self,
        producer: &mut ArchiveProducer,
        force: bool,
        event: impl FnOnce() -> ArchiveEvent,
    ) {
        if self.completed_snapshot.is_some() || (!force && self.archive_sequence == 0) {
            return;
        }
        let Some(archive) = self.detail_archive.as_ref() else { return; };
        self.archive_sequence = self.archive_sequence.saturating_add(1);
        // Refused records never rewind the terminal expectation.
        producer.record(archive, self.archive_sequence, event);
    }

    pub(super) fn archive_model_record(
        &mut self,
        producer: &mut ArchiveProducer,
        event: impl FnOnce() -> ArchiveEvent,
    ) {
        if self.completed_snapshot.is_some() {
            return;
        }
        self.model_archive_sequence = self.model_archive_sequence.saturating_add(1);
        if self.model_detail_archive.is_none()
            && let Some(tool_archive) = self.detail_archive.as_ref()
        {
            self.model_detail_archive = Some(Arc::new(Archive {
                family: ArchiveFamily::Model,
                home: tool_archive.home.clone(),
                thread_id: tool_archive.thread_id.clone(),
                turn_id: tool_archive.turn_id.clone(),
                runtime: tool_archive.runtime.clone(),
                ingress: Mutex::default(),
            }));
        }
        if let Some(archive) = self.model_detail_archive.as_ref() {
            producer.record(archive, self.model_archive_sequence, event);
        }
    }
}

impl ArchiveProducer {
    fn record(&mut self, archive: &Archive, sequence: u64, event: impl FnOnce() -> ArchiveEvent) {
        if let Some(reservation) = archive.reserve(sequence)
            && let Some(record) = reservation.charge(event())
        {
            self.pending.push((reservation, record));
        }
    }
}

impl TurnTimingState {
    pub fn bind_detail_archive(&self, home: &Path, thread_id: &str, turn_id: &str) {
        let mut state = self.state();
        if state.detail_archive.is_some() || state.completed_snapshot.is_some() {
            return;
        }
        state.detail_archive = Some(Arc::new(Archive {
            family: ArchiveFamily::Tool,
            home: home.into(),
            thread_id: thread_id.into(),
            turn_id: turn_id.into(),
            runtime: Handle::try_current().ok(),
            ingress: Mutex::default(),
        }));
    }

    pub async fn retain_overflow_details(
        &self,
        timing: &mut codex_protocol::protocol::TurnTiming,
        ephemeral: bool,
    ) {
        let skipped = self.missed_process_wait_attributions.load(Ordering::Acquire)
            & !PROCESS_WAIT_ATTRIBUTION_SEALED;
        if skipped > 0 {
            let evidence = timing
                .measurement_evidence
                .get_or_insert_with(|| json!({"schemaVersion":1}));
            evidence["processWaitAttribution"] = json!({"complete": false, "collectorContention": skipped});
        }
        // Seal both inventories under the turn lock. Independent writer
        // completions share the same wait window; neither can delay the other.
        let (tools, model) = {
            let state = self.state();
            (
                SealedArchive::new(
                    state.detail_archive.as_deref(), state.archive_sequence,
                    ArchiveFamily::Tool, timing.tool_call_timing_overflow,
                ),
                SealedArchive::new(
                    state.model_detail_archive.as_deref(), state.model_archive_sequence,
                    ArchiveFamily::Model, 0,
                ),
            )
        };
        let (tools, model) = tokio::join!(tools.receipt(ephemeral), model.receipt(ephemeral));
        for (key, receipt) in [("toolTimingOverflow", tools), ("modelTimingOverflow", model)] {
            if let Some(receipt) = receipt {
                timing.measurement_evidence.get_or_insert_with(|| json!({"schemaVersion":1}))[key] =
                    receipt;
            }
        }
    }
}

type SealResult = Result<(watch::Receiver<WriterProgress>, Arc<ArchiveShared>), &'static str>;

struct SealedArchive {
    observation: Option<SealResult>,
    expected: u64,
    owner_thread_id: Option<String>,
    family: ArchiveFamily,
    unrecorded_calls: u32,
}

impl SealedArchive {
    fn new(archive: Option<&Archive>, expected: u64, family: ArchiveFamily, unrecorded_calls: u32) -> Self {
        Self {
            observation: archive.filter(|_| expected != 0).map(|archive| archive.seal(expected)),
            expected,
            owner_thread_id: archive.map(|archive| archive.thread_id.clone()),
            family,
            unrecorded_calls,
        }
    }

    async fn receipt(self, ephemeral: bool) -> Option<Value> {
        let Self { observation, expected, owner_thread_id, family, unrecorded_calls } = self;
        if expected == 0 {
            return (unrecorded_calls > 0).then(|| json!({
                "schema_version": 1, "format": family.format(),
                "complete": false, "capture_bound": owner_thread_id.is_some(),
                "ephemeral": ephemeral,
                "reason": "overflow calls have no recorded journal events",
                "unrecorded_calls": unrecorded_calls,
            }));
        }
        let (reason, shared, pending) = match observation {
            Some(Ok((mut progress, shared))) => {
                let reason = match tokio::time::timeout(
                    TERMINAL_OBSERVATION,
                    progress.wait_for(|status| matches!(status, WriterProgress::Finished(_))),
                )
                .await
                {
                    Ok(Ok(_)) => None,
                    Ok(Err(_)) => Some("archive finalization worker failed"),
                    Err(_) => Some("archive observation timed out"),
                };
                // Finished takes precedence over a pending lookup key even at
                // the timeout boundary.
                let progress = progress.borrow();
                match &*progress {
                    WriterProgress::Finished(receipt) => return Some(receipt.clone()),
                    WriterProgress::Pending(id) if reason == Some("archive observation timed out") => {
                        (reason, Some(shared), Some(*id))
                    }
                    _ => (reason, Some(shared), None),
                }
            }
            Some(Err(reason)) => (Some(reason), None, None),
            None => (Some("overflow capture was not bound"), None, None),
        };
        let mut receipt = json!({
            "schema_version": 1, "format": family.format(),
            "complete": false, "capture_bound": owner_thread_id.is_some(), "ephemeral": ephemeral,
            "expected_records": expected,
            "reason": reason.unwrap_or("archive finalization worker failed"),
        });
        if let Some(shared) = shared {
            let ingress_missing = shared.ingress_missing.load(Ordering::Acquire);
            if ingress_missing != 0 {
                receipt["ingress_missing_records"] = ingress_missing.into();
            }
            let retention_omitted = shared.retention_omitted.load(Ordering::Acquire);
            if retention_omitted != 0 {
                receipt["retention_omitted_records"] = retention_omitted.into();
            }
        }
        if let Some(id) = pending {
            receipt["pending_retrieval"] = json!({
                "artifact_id": id.to_string(),
                "owner_thread_id": owner_thread_id,
                "availability": "pending",
            });
        }
        Some(receipt)
    }
}
