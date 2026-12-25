//! Shared receipt sequencer, bounded handoff and shutdown of the two asynchronous writers.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use crate::timing::process_clock_domain_id;

use super::Receipt;
use super::receipt_for;

use runtime::RuntimeAsyncRow;
use terminal::TerminalRow;

mod runtime;
mod terminal;

pub use runtime::{
    ClientRenderReceipt, Span, enqueue_runtime, prepare_runtime_async_lane, runtime_async_enabled,
};
pub use terminal::{
    AgentJoinObservation, AgentJoinState, CoreTerminalOutcome, DurableRolloutSpan, TerminalPhase,
    TerminalSpan, prepare_terminal_lane, record_agent_joined, record_core_terminal,
    terminal_enabled,
};

/// Logged by the caller of `drain_after_normal_shutdown` when it returns false.
pub const JOURNAL_DRAIN_UNCONFIRMED: &str = "runtime observation journal drain was not confirmed";

// One atomic reserves the global receipt sequence and a bounded async lane
// ticket together. A ticket orders rows even if a producer is descheduled
// before sending. Keep the two lane cursors and close/drain bits below the sequence.
const CURSOR_BITS: u32 = 9;
const QUEUE_CAPACITY: usize = 1 << (CURSOR_BITS - 1);
const CURSOR_MASK: u64 = (1 << CURSOR_BITS) - 1;
const LANE_BITS: u32 = CURSOR_BITS + 2;
const SEQUENCE_SHIFT: u32 = 2 * LANE_BITS;
const SEQUENCE_STEP: u64 = 1 << SEQUENCE_SHIFT;
const NO_LOSS: u64 = u64::MAX;
static SEQUENCER: AtomicU64 = AtomicU64::new(0);

pub(super) fn next_sequence() -> Option<u64> {
    // At 42 bits, the sequence limit is far beyond the total events that
    // can fit in a process's bounded journal segments.
    SEQUENCER
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |state| {
            state.checked_add(SEQUENCE_STEP)
        })
        .ok()
        .map(|old| (old >> SEQUENCE_SHIFT) + 1)
}

#[derive(Clone, Copy)]
enum AsyncLane {
    Runtime,
    Terminal,
}

impl AsyncLane {
    fn shift(self) -> u32 {
        match self {
            Self::Runtime => 0,
            Self::Terminal => LANE_BITS,
        }
    }

    fn tail(self, state: u64) -> u64 {
        (state >> self.shift()) & CURSOR_MASK
    }

    fn close_bit(self) -> u64 {
        1 << (self.shift() + CURSOR_BITS)
    }

    fn drain_bit(self) -> u64 {
        self.close_bit() << 1
    }
}

struct AsyncHandoffState {
    lane: AsyncLane,
    released: AtomicU64,
    first_loss_ns: AtomicU64,
    writer_stopped: AtomicBool,
}

impl AsyncHandoffState {
    fn new(lane: AsyncLane) -> Self {
        Self {
            lane,
            released: AtomicU64::new(0),
            first_loss_ns: AtomicU64::new(NO_LOSS),
            writer_stopped: AtomicBool::new(false),
        }
    }

    fn available(&self) -> bool {
        SEQUENCER.load(Ordering::Acquire) & self.lane.close_bit() == 0
            && !self.writer_stopped.load(Ordering::Acquire)
    }

    fn reserve(&self, at_ns: u64) -> Option<(u64, u64)> {
        let mut old = SEQUENCER.load(Ordering::Acquire);
        loop {
            if old & self.lane.close_bit() != 0 || self.writer_stopped.load(Ordering::Acquire) {
                return None;
            }
            let ticket = self.lane.tail(old);
            let released = self.released.load(Ordering::Acquire);
            // Outstanding tickets include producers descheduled before send.
            // A half-range bound makes occupied ring slots unambiguous.
            let queued = ticket.wrapping_sub(released) & CURSOR_MASK;
            let full = queued == QUEUE_CAPACITY as u64;
            let advanced = old.checked_add(SEQUENCE_STEP).filter(|_| !full);
            let new = if let Some(advanced) = advanced {
                let shift = self.lane.shift();
                (advanced & !(CURSOR_MASK << shift)) | (((ticket + 1) & CURSOR_MASK) << shift)
            } else {
                old | self.lane.close_bit()
            };
            match SEQUENCER.compare_exchange_weak(old, new, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) if advanced.is_some() => return Some((new >> SEQUENCE_SHIFT, ticket)),
                Ok(_) => {
                    self.publish_loss(at_ns);
                    return None;
                }
                Err(current) => old = current,
            }
        }
    }

    fn note_loss(&self, at_ns: u64) {
        let bit = self.lane.close_bit();
        if SEQUENCER.fetch_or(bit, Ordering::AcqRel) & bit == 0 {
            self.publish_loss(at_ns);
        }
    }

    fn request_drain(&self) {
        let close = self.lane.close_bit();
        // Never overwrite a loss close, including one whose winning producer
        // hasn't yet published the loss timestamp.
        let _ = SEQUENCER.try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
            (state & close == 0).then_some(state | close | self.lane.drain_bit())
        });
    }

    fn publish_loss(&self, at_ns: u64) {
        self.first_loss_ns.store(at_ns.min(NO_LOSS - 1), Ordering::Release);
    }
}

struct AsyncHandoff<T> {
    sender: mpsc::SyncSender<(u64, T)>,
    state: Arc<AsyncHandoffState>,
    worker: thread::Thread,
    completion: Mutex<mpsc::Receiver<()>>,
}

impl<T: Send + 'static> AsyncHandoff<T> {
    fn spawn(
        lane: AsyncLane,
        name: &str,
        write: impl FnOnce(AsyncReader<T>) + Send + 'static,
    ) -> Option<Self> {
        let (sender, receiver) = mpsc::sync_channel(QUEUE_CAPACITY);
        let (completion_sender, completion) = mpsc::channel();
        let state = Arc::new(AsyncHandoffState::new(lane));
        let worker_state = Arc::clone(&state);
        let worker = thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                // The last sender drops only as the writer exits. Channel
                // closure is repeatable evidence, unlike a consumed message.
                let _completion = completion_sender;
                write(AsyncReader::new(receiver, Arc::clone(&worker_state)));
                worker_state.writer_stopped.store(true, Ordering::Release);
            })
            .ok()?;
        Some(Self {
            sender,
            state,
            worker: worker.thread().clone(),
            completion: Mutex::new(completion),
        })
    }

    fn request_drain(&self) {
        self.state.request_drain();
        self.worker.unpark();
    }

    fn wait_for_stop(&self, timeout: Duration) -> bool {
        self.completion.try_lock().is_ok_and(|completion| {
            matches!(
                completion.recv_timeout(timeout),
                Err(mpsc::RecvTimeoutError::Disconnected)
            )
        })
    }

    fn available(&self) -> bool {
        self.state.available()
    }

    fn note_loss(&self, at_ns: u64) {
        self.state.note_loss(at_ns);
        self.worker.unpark();
    }

    fn send(&self, at_ns: u64, row: impl FnOnce(u64, Receipt) -> T) -> Option<Receipt> {
        let reservation = self.state.reserve(at_ns);
        let Some((sequence, ticket)) = reservation else {
            self.worker.unpark();
            return None;
        };
        let receipt = receipt_for(sequence, at_ns, at_ns);
        if self.sender.try_send((ticket, row(sequence, receipt.clone()))).is_err() {
            // Capacity is reserved before try_send. A handoff failure cannot
            // be bridged by pending later tickets (e.g. the writer exited).
            self.state.writer_stopped.store(true, Ordering::Release);
            self.worker.unpark();
            return None;
        }
        self.worker.unpark();
        Some(receipt)
    }
}

struct AsyncReader<T> {
    receiver: mpsc::Receiver<(u64, T)>,
    state: Arc<AsyncHandoffState>,
    pending: [Option<T>; QUEUE_CAPACITY],
    head: u64,
}

enum AsyncRead<T> {
    Row(T),
    Loss(u64),
    Closed,
}

impl<T> AsyncReader<T> {
    fn new(receiver: mpsc::Receiver<(u64, T)>, state: Arc<AsyncHandoffState>) -> Self {
        Self {
            receiver,
            state,
            pending: std::array::from_fn(|_| None),
            head: 0,
        }
    }

    fn read(&mut self) -> AsyncRead<T> {
        loop {
            if self.state.writer_stopped.load(Ordering::Acquire) {
                return AsyncRead::Closed;
            }
            if let Some(row) = self.pending[self.head as usize % QUEUE_CAPACITY].take() {
                self.head = (self.head + 1) & CURSOR_MASK;
                self.state.released.store(self.head, Ordering::Release);
                return AsyncRead::Row(row);
            }
            match self.receiver.try_recv() {
                Ok((ticket, row)) => {
                    self.pending[ticket as usize % QUEUE_CAPACITY] = Some(row);
                    continue;
                }
                Err(mpsc::TryRecvError::Disconnected) => return AsyncRead::Closed,
                Err(mpsc::TryRecvError::Empty) => {}
            }
            let packed = SEQUENCER.load(Ordering::Acquire);
            if packed & self.state.lane.close_bit() != 0
                && self.state.lane.tail(packed) == self.head
            {
                if packed & self.state.lane.drain_bit() != 0 {
                    return AsyncRead::Closed;
                }
                let loss = self.state.first_loss_ns.load(Ordering::Acquire);
                if loss != NO_LOSS {
                    return AsyncRead::Loss(loss);
                }
            }
            // A sender or the close winner unparks after publishing. Only
            // the writer can wait for an earlier reservation to arrive.
            thread::park();
        }
    }
}

static RUNTIME_ASYNC: OnceLock<Option<RuntimeAsyncSink>> = OnceLock::new();
type RuntimeAsyncSink = AsyncHandoff<RuntimeAsyncRow>;

static TERMINAL: OnceLock<Option<TerminalSink>> = OnceLock::new();
type TerminalSink = AsyncHandoff<TerminalRow>;

fn order_async_receipt(receipt: &mut Receipt, previous_at_ns: &mut u64) {
    // A previous ticket's occurrence was captured before this ticket was
    // acquired. Clamping to that occurrence keeps file order nondecreasing
    // without advancing a start past the point when its owner could proceed.
    *previous_at_ns = (*previous_at_ns).max(receipt.at_ns);
    receipt.ordered_at_ns = *previous_at_ns;
}

/// Close admission and wait for both already-prepared journal writers, using
/// one shared time budget. Use only after the standalone server's normal
/// drain, when it will not accept more work. A stopped writer may have hit
/// an I/O failure; only retained rows confer observation evidence.
pub fn drain_after_normal_shutdown(timeout: Duration) -> bool {
    let started = Instant::now();
    let runtime = RUNTIME_ASYNC.get().and_then(Option::as_ref);
    let terminal = TERMINAL.get().and_then(Option::as_ref);
    if let Some(sink) = runtime {
        sink.request_drain();
    }
    if let Some(sink) = terminal {
        sink.request_drain();
    }
    let runtime_stopped =
        runtime.is_none_or(|sink| sink.wait_for_stop(timeout.saturating_sub(started.elapsed())));
    let terminal_stopped =
        terminal.is_none_or(|sink| sink.wait_for_stop(timeout.saturating_sub(started.elapsed())));
    runtime_stopped && terminal_stopped
}
