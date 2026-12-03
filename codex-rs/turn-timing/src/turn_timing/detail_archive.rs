//! Bounded ingress for the native overflow journal. Sequence slots are
//! reserved under turn state, then filled after its guard drops. The writer
//! encodes and persists those slots in order on bounded blocking workers.
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use codex_protocol::protocol::{
    NextSampleBlockReason, ToolExecutionId, ToolLifecycleContext, ToolLifecycleTimerWait,
    TurnTimingToolCall, TurnTimingToolLifecycleEvent,
};
use codex_protocol::timing::{TurnTimingBlockingInterval, TurnTimingDependencyEdge};
use codex_tool_artifacts::capture::RawOutputArtifactTask;
use codex_tool_artifacts::{RawOutputArtifact, ToolOutputArtifactId};
use serde::Serialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::runtime::Handle;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot, watch};

use super::{PROCESS_WAIT_ATTRIBUTION_SEALED, TurnTimingState, TurnTimingStateInner};

const MAX_PENDING_RECORDS: usize = 1024;
const MAX_PENDING_RAW_BYTES: usize = 8 * 1024 * 1024;
// Only the blocking writer encodes, with one bounded JSONL buffer at a time.
const MAX_ENCODED_RECORD_BYTES: usize = 8 * 1024 * 1024;
const MAX_WRITE_BATCH_RECORDS: usize = 32;
const TERMINAL_OBSERVATION: Duration = Duration::from_millis(100);
// Limit concurrent encoding and disk work, not the number of live or idle archives.
static WRITER_SLOTS: Semaphore = Semaphore::const_new(16);

#[derive(Debug)]
pub(super) struct Archive {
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
        runtime.spawn(async move {
            let _abort_ingress = abort_ingress;
            let writer = Writer::new(&home, thread_id, turn_id, writer_shared, progress_tx, id);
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
        shared: Arc<ArchiveShared>,
        progress: watch::Sender<WriterProgress>,
        id: ToolOutputArtifactId,
    ) -> Self {
        let artifact = Arc::new(tokio::sync::Mutex::new(RawOutputArtifact::pending(home, &thread_id)));
        let task = RawOutputArtifactTask::spawn_pending_with_id(Arc::clone(&artifact), Default::default(), id);
        Self {
            artifact, task, thread_id, turn_id, shared, progress,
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
            "schema_version": 1, "format": "turn-timing-overflow-jsonl-v1",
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
        if let Some(reservation) = archive.reserve(self.archive_sequence)
            && let Some(record) = reservation.charge(event())
        {
            producer.pending.push((reservation, record));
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
        let (observation, expected, owner_thread_id) = {
            let state = self.state();
            if state.archive_sequence == 0 {
                if timing.tool_call_timing_overflow > 0 {
                    let evidence = timing
                        .measurement_evidence
                        .get_or_insert_with(|| json!({"schemaVersion":1}));
                    evidence["toolTimingOverflow"] = json!({
                        "schema_version": 1, "format": "turn-timing-overflow-jsonl-v1",
                        "complete": false, "capture_bound": state.detail_archive.is_some(),
                        "ephemeral": ephemeral,
                        "reason": "overflow calls have no recorded journal events",
                        "unrecorded_calls": timing.tool_call_timing_overflow,
                    });
                }
                return;
            }
            let Some(archive) = state.detail_archive.as_ref() else { return; };
            (
                archive.seal(state.archive_sequence),
                state.archive_sequence,
                archive.thread_id.clone(),
            )
        };
        let (reason, shared, pending) = match observation {
            Ok((mut progress, shared)) => {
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
                // Read the current projection again even at the timeout boundary:
                // finished state takes precedence over a pending lookup key.
                let progress = progress.borrow();
                match &*progress {
                    WriterProgress::Finished(receipt) => {
                        let evidence = timing.measurement_evidence
                            .get_or_insert_with(|| json!({"schemaVersion":1}));
                        evidence["toolTimingOverflow"] = receipt.clone();
                        return;
                    }
                    WriterProgress::Pending(id) if reason == Some("archive observation timed out") => {
                        (reason, Some(shared), Some(*id))
                    }
                    _ => (reason, Some(shared), None),
                }
            }
            Err(reason) => (Some(reason), None, None),
        };
        let mut receipt = json!({
            "schema_version": 1, "format": "turn-timing-overflow-jsonl-v1",
            "complete": false, "capture_bound": true, "ephemeral": ephemeral,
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
        let evidence = timing
            .measurement_evidence
            .get_or_insert_with(|| json!({"schemaVersion":1}));
        evidence["toolTimingOverflow"] = receipt;
    }
}
