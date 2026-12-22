//! Terminal journal admission, agent joins and durable rollout spans.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::ThreadId;
use crate::protocol::TurnAbortReason;

use super::AsyncHandoff;
use super::AsyncLane;
use super::AsyncRead;
use super::AsyncReader;
use super::TERMINAL;
use super::TerminalSink;
use super::order_async_receipt;
use super::super::EventFacts;
use super::super::Lane;
use super::super::LaneTarget;
use super::super::MAX_BYTES;
use super::super::GapReason;
use super::super::Receipt;
use super::super::TERMINAL_SUFFIX;
use super::super::journal_directory;
use super::super::occurrence_now;
use super::super::rollover_enabled;

const TERMINAL_LANE: &str = "terminal";
const MAX_TERMINAL_ID_BYTES: usize = 4096;

pub(super) struct TerminalRow {
    sequence: u64,
    receipt: Receipt,
    thread: String,
    turn: String,
    operation: String,
    observation: TerminalObservation,
}

/// Start the detached writer at startup or scope binding, never at a durability
/// boundary. True means a handoff is expected, not that a row persisted.
pub fn prepare_terminal_lane() -> bool {
    TERMINAL
        .get_or_init(|| {
            let directory = journal_directory()?.to_path_buf();
            // Even the first producer can read the initialized process clock.
            let _ = super::process_clock_domain_id();
            let rollover = rollover_enabled();
            TerminalSink::spawn(AsyncLane::Terminal, "terminal-observations", move |reader| {
                let _ = write_terminal_lane(directory, rollover, reader);
            })
        })
        .as_ref()
        .is_some_and(TerminalSink::available)
}

fn terminal_sink() -> Option<&'static TerminalSink> {
    TERMINAL.get()?.as_ref().filter(|sink| sink.available())
}

pub fn terminal_enabled() -> bool {
    terminal_sink().is_some()
}

impl AsyncHandoff<TerminalRow> {
    fn enqueue(
        &self,
        thread: &str,
        turn: &str,
        operation: &str,
        observation: TerminalObservation,
    ) -> Option<Receipt> {
        let at_ns = occurrence_now()?;
        if [thread, turn, operation]
            .into_iter()
            .any(|id| id.len() > MAX_TERMINAL_ID_BYTES)
        {
            self.note_loss(at_ns);
            return None;
        }
        let thread = thread.into();
        let turn = turn.into();
        let operation = operation.into();
        self.send(at_ns, |sequence, receipt| TerminalRow {
            sequence,
            receipt,
            thread,
            turn,
            operation,
            observation,
        })
    }
}

fn write_terminal_lane(
    directory: PathBuf,
    rollover: bool,
    mut reader: AsyncReader<TerminalRow>,
) -> Option<()> {
    let mut lane = Lane::open(&directory, TERMINAL_SUFFIX)?;
    let target = LaneTarget {
        directory: &directory,
        name: TERMINAL_LANE,
        suffix: TERMINAL_SUFFIX,
        limit: MAX_BYTES,
        rollover,
    };
    let mut previous_at_ns = 0;
    loop {
        match reader.read() {
            AsyncRead::Row(mut pending) => {
                order_async_receipt(&mut pending.receipt, &mut previous_at_ns);
                let (kind, data) = pending.observation.into_parts(pending.receipt.ordered_at_ns);
                let facts = EventFacts::new(
                    kind, [&pending.thread, &pending.turn, &pending.operation], &data, &[],
                );
                lane.write_async_row(&facts, pending.sequence, &pending.receipt, &target)?;
            }
            AsyncRead::Loss(first_dropped_at_ns) => {
                return lane.write_handoff_gap(first_dropped_at_ns, GapReason::TerminalHandoffLoss, &target);
            }
            AsyncRead::Closed => return None,
        }
    }
}

pub enum CoreTerminalOutcome {
    Success,
    Failed,
    Cancelled(TurnAbortReason),
}

impl CoreTerminalOutcome {
    pub const fn execution_label(&self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failed => "failed",
            Self::Cancelled(_) => "cancelled",
        }
    }

    pub const fn review_label(&self) -> &'static str {
        match self {
            Self::Success => "completed",
            Self::Failed | Self::Cancelled(_) => self.execution_label(),
        }
    }
}

pub fn record_core_terminal(scope: &str, turn: &str, outcome: CoreTerminalOutcome, persist: bool) {
    if let Some(sink) = terminal_sink() {
        let _ = sink.enqueue("", scope, turn, TerminalObservation::Core { outcome, persist });
    }
}

/// Terminal state of an exact assignment attempt observed by its selected-child wait.
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentJoinState {
    Completed,
    NeedsMain,
    Violated,
    Abandoned,
}

/// Content-free facts for the selected-child join observation.
#[derive(Serialize)]
pub struct AgentJoinObservation {
    pub child_thread_id: ThreadId,
    pub assignment_id: Uuid,
    pub attempt_id: Uuid,
    pub state: AgentJoinState,
    pub receipt_available: bool,
}

/// Hand off a selected-child join to the prepared lane; never wait for the writer.
pub fn record_agent_joined(scope: &str, operation: &str, join: AgentJoinObservation) {
    if let Some(sink) = terminal_sink() {
        let _ = sink.enqueue("", scope, operation, TerminalObservation::AgentJoined(join));
    }
}

#[derive(Clone, Copy)]
pub enum TerminalPhase {
    RolloutAppend,
    RolloutBarrier,
}

impl TerminalPhase {
    fn kinds_and_ack(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::RolloutAppend => (
                "terminal_rollout_append_started",
                "terminal_rollout_append_finished",
                "append_acknowledged",
            ),
            Self::RolloutBarrier => (
                "terminal_rollout_barrier_started",
                "terminal_rollout_barrier_finished",
                "barrier_acknowledged",
            ),
        }
    }
}

#[derive(Clone, Copy)]
enum TerminalSpanKind {
    Core(TerminalPhase),
    DurableRollout,
}

impl TerminalSpanKind {
    fn operation(self, turn: &str) -> &str {
        match self {
            Self::Core(_) => turn,
            Self::DurableRollout => "writer_barrier",
        }
    }

    fn started(self) -> (&'static str, Value) {
        match self {
            Self::Core(phase) => (phase.kinds_and_ack().0, Value::Null),
            Self::DurableRollout => (
                "durable_rollout_started",
                json!({"scope":"ordered_rollout_and_payload_sync_not_a_state_db_or_client_ack"}),
            ),
        }
    }

    fn finished_kind(self) -> &'static str {
        match self {
            Self::Core(phase) => phase.kinds_and_ack().1,
            Self::DurableRollout => "durable_rollout_finished",
        }
    }
}

enum TerminalEnd {
    Acknowledged(TerminalPhase),
    Error,
    Abandoned,
    RolloutSynced {
        materialized: bool,
        pending_items: usize,
        namespace_sync_pending: bool,
    },
}

impl TerminalEnd {
    fn into_parts(self) -> (&'static str, Value) {
        match self {
            Self::Acknowledged(phase) => (phase.kinds_and_ack().2, Value::Null),
            Self::Error => ("error", Value::Null),
            Self::Abandoned => ("abandoned", Value::Null),
            Self::RolloutSynced {
                materialized,
                pending_items,
                namespace_sync_pending,
            } => {
                let reason = if materialized {
                    "exact_index_revision_unavailable_at_sync"
                } else {
                    "index_not_materialized"
                };
                (
                    "synced",
                    json!({
                        "checkpoint":{"available":false, "reason":reason},
                        "materialized":materialized,
                        "pending_items":pending_items,
                        "namespace_sync_pending":namespace_sync_pending,
                    }),
                )
            }
        }
    }
}

enum TerminalObservation {
    Core {
        outcome: CoreTerminalOutcome,
        persist: bool,
    },
    AgentJoined(AgentJoinObservation),
    Start {
        kind: TerminalSpanKind,
        file_at_ns: Arc<AtomicU64>,
    },
    Finish {
        kind: TerminalSpanKind,
        start: Receipt,
        file_at_ns: Arc<AtomicU64>,
        end: TerminalEnd,
    },
}

impl TerminalObservation {
    fn into_parts(self, at_ns: u64) -> (&'static str, Value) {
        match self {
            Self::Core { outcome, persist } => {
                let label = outcome.execution_label();
                let data = match outcome {
                    CoreTerminalOutcome::Success | CoreTerminalOutcome::Failed => {
                        json!({"outcome":label, "persist":persist})
                    }
                    CoreTerminalOutcome::Cancelled(reason) => {
                        json!({"outcome":label, "reason":reason, "persist":persist})
                    }
                };
                ("core_terminal", data)
            }
            Self::AgentJoined(join) => ("agent_joined", json!(join)),
            Self::Start { kind, file_at_ns } => {
                file_at_ns.store(at_ns, Ordering::Relaxed);
                kind.started()
            }
            Self::Finish { kind, start, file_at_ns, end } => {
                let (outcome, facts) = end.into_parts();
                (
                    kind.finished_kind(),
                    json!({"start_event_id":start.id, "start_ns":file_at_ns.load(Ordering::Relaxed), "outcome":outcome, "facts":facts}),
                )
            }
        }
    }
}

/// Terminal-only span. Queue admission is not a receipt of journal persistence.
pub struct TerminalSpan {
    span: QueuedTerminalSpan,
    phase: TerminalPhase,
}

pub struct DurableRolloutSpan(QueuedTerminalSpan);

struct QueuedTerminalSpan {
    start: Option<Receipt>,
    file_at_ns: Arc<AtomicU64>,
    kind: TerminalSpanKind,
    thread: String,
    turn: String,
}

impl TerminalSpan {
    pub fn start(phase: TerminalPhase, thread: &str, turn: &str) -> Option<Self> {
        Some(Self {
            span: QueuedTerminalSpan::start(TerminalSpanKind::Core(phase), thread, turn)?,
            phase,
        })
    }

    pub fn finish(mut self, acknowledged: bool) {
        self.span.close(if acknowledged {
            TerminalEnd::Acknowledged(self.phase)
        } else {
            TerminalEnd::Error
        });
    }

    /// Observe the actual recorder barrier. This does not prepare or wait for the lane.
    pub fn start_durable_rollout(thread: &str) -> Option<DurableRolloutSpan> {
        QueuedTerminalSpan::start(TerminalSpanKind::DurableRollout, thread, "")
            .map(DurableRolloutSpan)
    }
}

impl DurableRolloutSpan {
    pub fn fail(mut self) {
        self.0.close(TerminalEnd::Error);
    }

    pub fn finish(
        mut self,
        materialized: bool,
        pending_items: usize,
        namespace_sync_pending: bool,
    ) {
        self.0.close(TerminalEnd::RolloutSynced {
            materialized,
            pending_items,
            namespace_sync_pending,
        });
    }
}

impl QueuedTerminalSpan {
    fn start(kind: TerminalSpanKind, thread: &str, turn: &str) -> Option<Self> {
        let sink = terminal_sink()?;
        let file_at_ns = Arc::new(AtomicU64::new(0));
        let start = sink.enqueue(
            thread,
            turn,
            kind.operation(turn),
            TerminalObservation::Start { kind, file_at_ns: Arc::clone(&file_at_ns) },
        )?;
        Some(Self {
            start: Some(start),
            file_at_ns,
            kind,
            thread: thread.into(),
            turn: turn.into(),
        })
    }

    fn close(&mut self, end: TerminalEnd) {
        if let Some(start) = self.start.take()
            && let Some(sink) = terminal_sink()
        {
            let _ = sink.enqueue(
                &self.thread,
                &self.turn,
                self.kind.operation(&self.turn),
                TerminalObservation::Finish {
                    kind: self.kind,
                    start,
                    file_at_ns: Arc::clone(&self.file_at_ns),
                    end,
                },
            );
        }
    }
}

impl Drop for QueuedTerminalSpan {
    fn drop(&mut self) {
        self.close(TerminalEnd::Abandoned);
    }
}
