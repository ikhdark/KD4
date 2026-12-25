use std::fmt;
use std::ops::Deref;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::sync::SemaphorePermit;
use tokio::sync::mpsc;
use tokio::sync::watch;

/// Largest individual stdin payload, including direct in-process callers.
pub const MAX_STDIN_CHUNK_BYTES: usize = 4 * 1024 * 1024;
const PROCESS_STDIN_BYTES: usize = 8 * 1024 * 1024;
const GLOBAL_STDIN_BYTES: usize = 32 * 1024 * 1024;
const SMALL_STDIN_CHUNK_BYTES: u32 = 4 * 1024;
const GLOBAL_SMALL_STDIN_BYTES: usize = 64 * 1024;
static GLOBAL_BULK_STDIN: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(GLOBAL_STDIN_BYTES - GLOBAL_SMALL_STDIN_BYTES)));
static GLOBAL_SMALL_STDIN: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(GLOBAL_SMALL_STDIN_BYTES)));
const DIAGNOSTIC_TARGET: &str = "codex_utils_pty::stdin_custody";
static DIAGNOSTIC_GLOBAL_BYTES: AtomicUsize = AtomicUsize::new(0);
static NEXT_DIAGNOSTIC_CHANNEL: AtomicU64 = AtomicU64::new(1);

/// Failure to admit input. Owned sends return the original, unsent payload.
pub enum StdinSendError<T = Vec<u8>> {
    Closed(T),
    TooLarge {
        payload: T,
        actual: usize,
        limit: usize,
    },
}

impl<T> fmt::Debug for StdinSendError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Stdin may contain credentials; never include the unsent bytes.
        match self {
            Self::Closed(_) => f.write_str("StdinSendError::Closed"),
            Self::TooLarge { actual, limit, .. } => f
                .debug_struct("StdinSendError::TooLarge")
                .field("actual", actual)
                .field("limit", limit)
                .finish(),
        }
    }
}

impl<T> fmt::Display for StdinSendError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed(_) => f.write_str("channel closed"),
            Self::TooLarge { actual, limit, .. } => {
                f.write_str(&stdin_chunk_too_large(actual, limit))
            }
        }
    }
}

/// The refusal of a chunk over the limit, for callers that check the size before sending.
pub fn stdin_chunk_too_large(actual: &impl fmt::Display, limit: &impl fmt::Display) -> String {
    format!("stdin chunk contains {actual} bytes; limit is {limit} bytes; input was not accepted")
}

impl<T> std::error::Error for StdinSendError<T> {}

impl StdinSendError<()> {
    fn with_payload<T>(self, payload: T) -> StdinSendError<T> {
        match self {
            Self::Closed(()) => StdinSendError::Closed(payload),
            Self::TooLarge { actual, limit, .. } => StdinSendError::TooLarge {
                payload,
                actual,
                limit,
            },
        }
    }
}

async fn acquire_global_stdin(
    length: u32,
) -> Result<OwnedSemaphorePermit, tokio::sync::AcquireError> {
    let bulk = Arc::clone(&*GLOBAL_BULK_STDIN).acquire_many_owned(length);
    if length > SMALL_STDIN_CHUNK_BYTES {
        return bulk.await;
    }
    // Keep bulk traffic on its FIFO semaphore. An interactive write may use
    // the reserved headroom if bulk is blocked; both lanes share the hard cap.
    tokio::select! {
        biased;
        permit = bulk => permit,
        permit = Arc::clone(&*GLOBAL_SMALL_STDIN).acquire_many_owned(length) => permit,
    }
}

struct CustodyDiagnostics {
    channel: u64,
    // The high bit marks a sampled burst. Updating it with the byte count
    // lets a drain clear only its own burst, even when new sends race it.
    state: AtomicUsize,
}

#[derive(Clone, Copy)]
enum CustodyChange {
    Reserved { wait_micros: u128 },
    Released,
}

impl CustodyDiagnostics {
    fn record(&self, bytes: usize, change: CustodyChange) {
        const MIB: usize = 1024 * 1024;
        const SAMPLED: usize = 1 << (usize::BITS - 1);
        if bytes == 0 {
            return;
        }
        let count_after = |previous| match change {
            CustodyChange::Reserved { .. } => previous + bytes,
            CustodyChange::Released => previous - bytes,
        };
        let previous_state = self
            .state
            .update(Ordering::Relaxed, Ordering::Relaxed, |state| {
                let resident = count_after(state & !SAMPLED);
                let sampled = resident != 0 && (state & SAMPLED != 0 || resident >= MIB);
                if sampled { resident | SAMPLED } else { resident }
            });
        let previous = previous_state & !SAMPLED;
        let resident = count_after(previous);
        let (phase, wait_micros, global) = match change {
            CustodyChange::Reserved { wait_micros } => (
                "reserved",
                wait_micros,
                DIAGNOSTIC_GLOBAL_BYTES.fetch_add(bytes, Ordering::Relaxed) + bytes,
            ),
            CustodyChange::Released => (
                "released",
                0,
                DIAGNOSTIC_GLOBAL_BYTES.fetch_sub(bytes, Ordering::Relaxed) - bytes,
            ),
        };
        // Coalesce by MiB boundary and report the end of the sampled burst.
        // Counters are diagnostic; never log bytes, command, path or credentials.
        if (resident == 0 && previous_state & SAMPLED != 0)
            || resident / MIB != previous / MIB
        {
            log::debug!(target: DIAGNOSTIC_TARGET,
                "stdin_custody channel={} phase={} bytes={} resident={} global={} wait_us={}",
                self.channel, phase, bytes,
                resident, global, wait_micros);
        }
    }
}

/// Accepted input retains its byte custody until the actual writer consumes or
/// discards it, not merely until an RPC acknowledges channel admission.
pub struct StdinPayload {
    bytes: Vec<u8>,
    charged_len: usize,
    _budgets: Option<(OwnedSemaphorePermit, OwnedSemaphorePermit)>,
    diagnostics: Option<Arc<CustodyDiagnostics>>,
}

#[cfg(windows)]
impl StdinPayload {
    /// Windows input normalization may shrink the bytes, but the allocation
    /// remains charged for its original length until the writer releases it.
    pub(crate) fn bytes_for_normalization(&mut self) -> &mut Vec<u8> {
        &mut self.bytes
    }
}

impl Drop for StdinPayload {
    fn drop(&mut self) {
        if let Some(diagnostics) = &self.diagnostics {
            diagnostics.record(self.charged_len, CustodyChange::Released);
        }
    }
}

impl Deref for StdinPayload {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}

#[derive(Clone)]
pub struct StdinSender {
    sender: mpsc::Sender<StdinPayload>,
    admission_order: Arc<Semaphore>,
    admission_closed: Arc<watch::Sender<bool>>,
    budget: Arc<Semaphore>,
    diagnostics: Option<Arc<CustodyDiagnostics>>,
}

/// Admitted input: an outstanding permit may commit after admission closes.
/// The pipe cannot acknowledge EOF until every such permit is sent or dropped.
pub struct StdinPermit<'a> {
    slot: mpsc::Permit<'a, StdinPayload>,
    payload: StdinPayload,
    _turn: SemaphorePermit<'a>,
}

struct StdinReservation<'a> {
    slot: mpsc::Permit<'a, StdinPayload>,
    budgets: Option<(OwnedSemaphorePermit, OwnedSemaphorePermit)>,
    diagnostics: Option<Arc<CustodyDiagnostics>>,
    diagnostic_started: Option<std::time::Instant>,
    turn: SemaphorePermit<'a>,
}

impl<'a> StdinReservation<'a> {
    fn finish(self, bytes: Vec<u8>) -> StdinPermit<'a> {
        if let (Some(diagnostics), Some(started)) = (&self.diagnostics, self.diagnostic_started) {
            diagnostics.record(
                bytes.len(),
                CustodyChange::Reserved { wait_micros: started.elapsed().as_micros() },
            );
        }
        StdinPermit {
            slot: self.slot,
            payload: StdinPayload {
                charged_len: bytes.len(),
                bytes,
                _budgets: self.budgets,
                diagnostics: self.diagnostics,
            },
            _turn: self.turn,
        }
    }
}

impl StdinPermit<'_> {
    /// Synchronous commit for callers that atomically record write identities.
    pub fn send(self) {
        self.slot.send(self.payload);
    }
}

pub fn stdin_channel(capacity: usize) -> (StdinSender, mpsc::Receiver<StdinPayload>) {
    let (sender, receiver) = mpsc::channel(capacity);
    (
        StdinSender {
            sender,
            admission_order: Arc::new(Semaphore::new(1)),
            admission_closed: Arc::new(watch::Sender::new(false)),
            budget: Arc::new(Semaphore::new(PROCESS_STDIN_BYTES)),
            diagnostics: log::log_enabled!(target: DIAGNOSTIC_TARGET, log::Level::Debug).then(|| {
                Arc::new(CustodyDiagnostics {
                    channel: NEXT_DIAGNOSTIC_CHANNEL.fetch_add(1, Ordering::Relaxed),
                    state: AtomicUsize::new(0),
                })
            }),
        },
        receiver,
    )
}

impl StdinSender {
    pub(crate) fn close_admission(&self) {
        self.admission_closed.send_replace(true);
    }

    async fn closed(&self) {
        let mut admission = self.admission_closed.subscribe();
        tokio::select! {
            _ = admission.wait_for(|closed| *closed) => {},
            _ = self.sender.closed() => {},
        }
    }

    async fn reserve_len(&self, length: usize) -> Result<StdinReservation<'_>, StdinSendError<()>> {
        if length > MAX_STDIN_CHUNK_BYTES {
            return Err(StdinSendError::TooLarge {
                payload: (),
                actual: length,
                limit: MAX_STDIN_CHUNK_BYTES,
            });
        }
        let diagnostic_started = self.diagnostics.as_ref().map(|_| std::time::Instant::now());
        // Hold the FIFO turn until commit (or cancellation). Small writes may
        // bypass bulk only across channels, not earlier writes on this channel.
        let closed = self.closed();
        tokio::pin!(closed);
        let turn = tokio::select! {
            biased;
            _ = &mut closed => return Err(StdinSendError::Closed(())),
            turn = self.admission_order.acquire() => turn,
        }
        .map_err(|_| StdinSendError::Closed(()))?;
        // A full local queue must not park any shared byte permits. The FIFO
        // turn prevents other writes from overtaking this slot reservation.
        let slot = tokio::select! {
            biased;
            _ = &mut closed => return Err(StdinSendError::Closed(())),
            slot = self.sender.reserve() => slot,
        }
        .map_err(|_| StdinSendError::Closed(()))?;
        let budgets = if length == 0 {
            // An empty write consumes a channel slot, not a byte permit.
            None
        } else {
            let length = length as u32;
            // A blocked child must not claim global permits while waiting for
            // its own budget.
            let process = tokio::select! {
                biased;
                _ = &mut closed => return Err(StdinSendError::Closed(())),
                permit = Arc::clone(&self.budget).acquire_many_owned(length) => permit,
            }
            .map_err(|_| StdinSendError::Closed(()))?;
            let global = tokio::select! {
                biased;
                _ = &mut closed => return Err(StdinSendError::Closed(())),
                permit = acquire_global_stdin(length) => permit,
            }
            .map_err(|_| StdinSendError::Closed(()))?;
            Some((process, global))
        };
        // This final admission check orders a reservation against close even
        // if both branches became ready during the last budget or slot poll.
        if *self.admission_closed.borrow() || self.sender.is_closed() {
            return Err(StdinSendError::Closed(()));
        }
        Ok(StdinReservation {
            slot,
            budgets,
            diagnostics: self.diagnostics.clone(),
            diagnostic_started,
            turn,
        })
    }

    /// Reserve custody for an already materialized caller payload. Until byte
    /// admission, pending caller buffers are outside the PTY custody budget.
    pub async fn reserve(&self, bytes: Vec<u8>) -> Result<StdinPermit<'_>, StdinSendError> {
        let reservation = match self.reserve_len(bytes.len()).await {
            Ok(reservation) => reservation,
            Err(error) => return Err(error.with_payload(bytes)),
        };
        // Do not retain uncharged spare capacity supplied by the caller.
        Ok(reservation.finish(bytes.into_boxed_slice().into_vec()))
    }

    pub async fn send(&self, bytes: Vec<u8>) -> Result<(), StdinSendError> {
        self.reserve(bytes).await?.send();
        Ok(())
    }

    /// Wait for byte and channel capacity before materializing the writer's
    /// copy. The caller's borrowed bytes are not owned or charged by the PTY.
    pub async fn send_slice(&self, bytes: &[u8]) -> Result<(), StdinSendError<()>> {
        self.reserve_len(bytes.len())
            .await?
            .finish(bytes.to_vec())
            .send();
        Ok(())
    }
}
