mod snapshot;
mod types;

use std::collections::HashMap;
use std::collections::VecDeque;
use std::future::Future;
use std::io::BufReader;
use std::io::BufWriter;
use std::io::Write;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Instant;

use codex_code_mode_protocol::CancellationCause;
use serde_json::Value as JsonValue;
use tokio::sync::Mutex;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tokio_util::task::task_tracker::TaskTrackerToken;

pub(crate) use self::types::CellEvent;
pub(crate) use self::types::CellId;
pub(crate) use self::types::CreateCellRequest;
pub(crate) use self::types::Error;
pub(crate) use self::types::ImageDetail;
use codex_code_mode_protocol::NestedCancellation;

pub(crate) use self::types::NestedToolCall;
pub(crate) use self::types::ObserveMode;
pub(crate) use self::types::OutputItem;
pub(crate) use self::types::SessionRuntimeDelegate;
pub(crate) use self::types::ToolKind;
pub(crate) use self::types::ToolName;
use crate::TaskFailureHandler;
use crate::cell_actor::CellActor;
use crate::cell_actor::CellError;
use crate::cell_actor::CellEventFuture;
use crate::cell_actor::CellHandle;
use crate::cell_actor::CellHost;
use crate::cell_actor::CellState;
use crate::cell_actor::CellToolCall;
use crate::cell_actor::CompletionCommit;
use crate::runtime::StoredValue;
use crate::runtime::stored_value_limit_message;
use crate::runtime::stored_values_with_writes_within_limits;

type RuntimeEventFuture = Pin<Box<dyn Future<Output = Result<CellEvent, Error>> + Send + 'static>>;
type CachedToolCatalog = (
    Arc<[codex_code_mode_protocol::ToolDefinition]>,
    Arc<crate::runtime::EnabledToolCatalog>,
);
const TERMINAL_CELL_CACHE_CAPACITY: usize = 256;
/// Output retained for re-observing delivered terminal events, matching the
/// session's stored-value budget. Oversized events spill to owned temporary files.
const TERMINAL_CELL_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;
const TERMINAL_REPLAY_MAX_BYTES: usize = 128 * 1024 * 1024;
const MAX_ACTIVE_CELLS: usize = 8;
const CELL_INPUT_BYTES_PER_SLOT: usize = 2 * 1024 * 1024;
const TERMINAL_SPILL_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(100);
const TERMINAL_SPILL_JOBS: usize = 2;
const TERMINAL_SPILL_BYTES: usize = 128 * 1024 * 1024;
const SNAPSHOT_COMMIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);
// Bound durable preparation across sessions, not just through each session's
// one-at-a-time commit gate. Charge estimated additional resident output.
const SNAPSHOT_PREP_BYTES_LIMIT: usize = 384 * 1024 * 1024;
static SNAPSHOT_PREP_JOBS: Semaphore = Semaphore::const_new(4);
static SNAPSHOT_PREP_BYTES: Semaphore = Semaphore::const_new(SNAPSHOT_PREP_BYTES_LIMIT);
const TERMINAL_COPY_BYTES_LIMIT: usize = 256 * 1024 * 1024;
static TERMINAL_COPY_BYTES: Semaphore = Semaphore::const_new(TERMINAL_COPY_BYTES_LIMIT);
static TERMINAL_COPY_JOBS: Semaphore = Semaphore::const_new(4);

fn cell_admission_slots(input_bytes: usize, capacity: usize) -> u32 {
    // Charge known input pressure, not a model's claimed workload or an
    // estimate of JS execution time. Retain a hard isolate-count ceiling.
    (1 + input_bytes / CELL_INPUT_BYTES_PER_SLOT).min(capacity) as u32
}

#[derive(Default)]
struct TerminalCellCache {
    events: HashMap<CellId, (Arc<CachedCellEvent>, usize)>,
    pending_yields: HashMap<CellId, (Vec<OutputItem>, usize)>,
    order: VecDeque<CellId>,
    retained_bytes: usize,
    // Bounded lifecycle evidence only, never inferred from allocated IDs.
    expired: VecDeque<(CellId, bool)>,
}

enum CachedCellEvent {
    Inline(Arc<CellEvent>, usize),
    Durable(Arc<snapshot::CompletedSnapshotEvent>),
    // Lifecycle survives payload eviction without reopening the spill under a lock.
    Spilled(Option<TerminalSpill>, usize, Option<bool>),
}

struct TerminalSpill {
    owned: Option<OwnedTerminalSpill>,
    runtime: tokio::runtime::Handle,
}

struct OwnedTerminalSpill {
    // Drop the file before releasing the tracker token.
    file: tempfile::NamedTempFile,
    _storage_owner: TaskTrackerToken,
}

impl TerminalSpill {
    fn file(&self) -> &tempfile::NamedTempFile {
        &self.owned.as_ref().unwrap_or_else(|| unreachable!("live spill owns its file")).file
    }

    fn runtime_handle(&self) -> tokio::runtime::Handle {
        tokio::runtime::Handle::try_current().unwrap_or_else(|_| self.runtime.clone())
    }
}

impl Drop for TerminalSpill {
    fn drop(&mut self) {
        // An observation cancelled before blocking admission can hold the last
        // alias. Keep the storage token until the private file has been dropped.
        if let Some(owned) = self.owned.take() {
            drop(self.runtime_handle().spawn_blocking(move || drop(owned)));
        }
    }
}

// serde_json emits many small writes. Flush explicitly so an I/O error cannot
// be hidden by BufWriter::drop before a receipt or snapshot is published.
fn write_buffered_json(writer: impl Write, value: &impl serde::Serialize) -> Result<(), String> {
    let mut writer = BufWriter::new(writer);
    serde_json::to_writer(&mut writer, value).map_err(|error| error.to_string())?;
    writer.flush().map_err(|error| error.to_string())
}

impl CachedCellEvent {
    // Called only after admission, off the async runtime and outside lifecycle locks.
    fn spill(
        &self,
        storage_tasks: &TaskTracker,
        byte_budget: &Arc<Semaphore>,
    ) -> Result<Option<Arc<Self>>, String> {
        let Self::Inline(event, resident_bytes) = self else {
            unreachable!("only inline events can spill");
        };
        // The caller already covers the resident source. Admit any additional
        // encoded bytes before writing the file, without making a payload copy.
        let mut counter = crate::runtime::JsonByteCounter::default();
        serde_json::to_writer(&mut counter, event.as_ref()).map_err(|error| error.to_string())?;
        let spill_weight = counter.bytes.saturating_add(cell_event_fixed_bytes(event));
        let additional = spill_weight.saturating_sub(*resident_bytes);
        let Ok(additional) = u32::try_from(additional) else { return Ok(None) };
        let Ok(_encoded_budget) = Arc::clone(byte_budget).try_acquire_many_owned(additional) else {
            return Ok(None);
        };
        let mut file = tempfile::NamedTempFile::new().map_err(|error| error.to_string())?;
        write_buffered_json(file.as_file_mut(), event.as_ref())?;
        let spill = TerminalSpill {
            owned: Some(OwnedTerminalSpill {
                file,
                _storage_owner: storage_tasks.token(),
            }),
            runtime: tokio::runtime::Handle::current(),
        };
        Ok(Some(Arc::new(Self::Spilled(
            Some(spill),
            (*resident_bytes).max(spill_weight),
            terminal_completion(event),
        ))))
    }

    fn read(&self) -> Result<CellEvent, Error> {
        match self {
            Self::Inline(event, _) => Ok(event.as_ref().clone()),
            Self::Durable(event) => Ok(event.read()),
            Self::Spilled(Some(spill), _, completed) => spill.file().reopen()
                .map_err(|error| {
                    let state = match completed {
                        Some(true) => "completed",
                        Some(false) => "was interrupted",
                        None => "ended",
                    };
                    Error::Runtime(format!(
                        "terminal cell result is unavailable: {error}; the cell {state}; do not replay its effects"
                    ))
                })
                .and_then(|file| serde_json::from_reader(BufReader::new(file)).map_err(|error| Error::Runtime(
                    format!("terminal cell result cannot be decoded: {error}; do not replay its effects")
                ))),
            Self::Spilled(None, ..) => Err(Error::ShuttingDown),
        }
    }
}

impl TerminalCellCache {
    fn lookup(&self, cell_id: &CellId) -> Result<(Arc<CachedCellEvent>, usize), Error> {
        self.events
            .get(cell_id)
            .map(|(event, _)| {
                let bytes = match event.as_ref() {
                    CachedCellEvent::Inline(_, bytes) | CachedCellEvent::Spilled(_, bytes, _) => *bytes,
                    CachedCellEvent::Durable(event) => event.replay_bytes(),
                };
                (Arc::clone(event), bytes)
            })
            .ok_or_else(|| match self.expired.iter().find(|(id, _)| id == cell_id) {
                Some((_, completed)) => Error::ExpiredResult {
                    cell_id: cell_id.clone(),
                    completed: *completed,
                },
                None => Error::MissingCell(cell_id.clone()),
            })
    }

    fn retain_initial_yield(&mut self, cell_id: CellId, items: Vec<OutputItem>) {
        let bytes = output_items_resident_bytes(&items);
        self.retained_bytes = self.retained_bytes.saturating_add(bytes);
        self.pending_yields.insert(cell_id, (items, bytes));
    }

    fn take_initial_yield(&mut self, cell_id: &CellId) -> Option<Vec<OutputItem>> {
        let (items, bytes) = self.pending_yields.remove(cell_id)?;
        self.retained_bytes = self.retained_bytes.saturating_sub(bytes);
        Some(items)
    }

    fn entry(&self, cell_id: &CellId) -> Option<Arc<CachedCellEvent>> {
        self.events.get(cell_id).map(|(event, _)| Arc::clone(event))
    }

    fn take_spills(&mut self) -> Vec<Arc<CachedCellEvent>> {
        let mut retired = Vec::new();
        for (event, _) in self.events.values_mut() {
            if let CachedCellEvent::Spilled(Some(_), bytes, completed) = event.as_ref() {
                // Keep the shutdown lookup and lifecycle result for this ID.
                let marker = Arc::new(CachedCellEvent::Spilled(None, *bytes, *completed));
                retired.push(std::mem::replace(event, marker));
            }
        }
        retired
    }

    // Move spilled files out of the cache so their final drop cannot unlink
    // while the caller holds the cache or cell-registry lock.
    fn insert_cached(
        &mut self,
        cell_id: CellId,
        (event, bytes): (Arc<CachedCellEvent>, usize),
        retired_spills: &mut Vec<Arc<CachedCellEvent>>,
    ) {
        self.expired.retain(|(id, _)| id != &cell_id);
        if let Some((event, replaced)) = self.events.insert(cell_id.clone(), (event, bytes)) {
            self.retained_bytes = self.retained_bytes.saturating_sub(replaced);
            retire_spill(event, retired_spills);
        } else {
            self.order.push_back(cell_id);
        }
        self.retained_bytes = self.retained_bytes.saturating_add(bytes);
        loop {
            let expired = if self.order.len() > TERMINAL_CELL_CACHE_CAPACITY {
                self.order.pop_front()
            } else if self.retained_bytes > TERMINAL_CELL_CACHE_MAX_BYTES {
                // Byte pressure cannot be relieved by evicting a spill. Keep
                // the newest charged receipt, even if it alone exceeds the cap.
                let mut charged = self.order.iter().enumerate().filter(|(_, id)| {
                    self.events.get(*id).is_some_and(|(_, bytes)| *bytes != 0)
                        || self.pending_yields.contains_key(*id)
                });
                let first = charged.next().map(|(idx, _)| idx);
                if charged.next().is_none() {
                    break;
                }
                first.and_then(|idx| self.order.remove(idx))
            } else {
                break;
            };
            let Some(expired) = expired else {
                break;
            };
            self.take_initial_yield(&expired);
            if let Some((event, expired_bytes)) = self.events.remove(&expired) {
                self.retained_bytes = self.retained_bytes.saturating_sub(expired_bytes);
                // Spilled receipts exceed the byte cap but may still represent
                // interruption. Do not hydrate disk data under this cache lock.
                let completed = match event.as_ref() {
                    CachedCellEvent::Inline(event, _) => terminal_completion(event),
                    CachedCellEvent::Durable(event) => event.completion(),
                    CachedCellEvent::Spilled(_, _, completed) => *completed,
                };
                if let Some(completed) = completed {
                    self.expired.push_back((expired, completed));
                }
                while self.expired.len() > TERMINAL_CELL_CACHE_CAPACITY {
                    self.expired.pop_front();
                }
                retire_spill(event, retired_spills);
            }
        }
    }
}

fn retire_spill(event: Arc<CachedCellEvent>, retired_spills: &mut Vec<Arc<CachedCellEvent>>) {
    if matches!(event.as_ref(), CachedCellEvent::Spilled(Some(_), ..)) {
        retired_spills.push(event);
    }
}

fn drop_cached_on_blocking_thread(event: Arc<CachedCellEvent>) {
    if let Some(CachedCellEvent::Spilled(Some(mut spill), ..)) = Arc::into_inner(event) {
        drop(spill.owned.take());
    }
}

async fn observation_release(release: Option<&CancellationToken>) {
    match release {
        Some(release) => release.cancelled().await,
        None => std::future::pending().await,
    }
}

fn terminal_completion(event: &CellEvent) -> Option<bool> {
    match event {
        CellEvent::Completed { .. } => Some(true),
        CellEvent::Terminated { .. } => Some(false),
        _ => None,
    }
}

fn cell_event_items(event: &CellEvent) -> &Vec<OutputItem> {
    match event {
        CellEvent::Yielded { content_items }
        | CellEvent::ExplicitYield { content_items }
        | CellEvent::Terminated { content_items }
        | CellEvent::Completed { content_items, .. } => content_items,
    }
}

fn cell_event_fixed_bytes(event: &CellEvent) -> usize {
    std::mem::size_of::<CellEvent>().saturating_add(
        cell_event_items(event).capacity().saturating_mul(std::mem::size_of::<OutputItem>()),
    )
}

// Account for retained allocations without rescanning string contents. Each
// receipt's encoding is charged separately when it actually owns one.
pub(crate) fn output_items_resident_bytes(items: &Vec<OutputItem>) -> usize {
    items.iter().fold(
        items.capacity().saturating_mul(std::mem::size_of::<OutputItem>()),
        |bytes, item| bytes.saturating_add(item.retained_payload_bytes()),
    )
}

fn cell_event_resident_bytes(event: &CellEvent) -> usize {
    let error_bytes = match event {
        CellEvent::Completed { error_text, .. } => error_text.as_ref().map_or(0, String::capacity),
        _ => 0,
    };
    std::mem::size_of::<CellEvent>().saturating_add(error_bytes)
        .saturating_add(output_items_resident_bytes(cell_event_items(event)))
}

// Copies on the observation/cancellation path can outlive a dropped waiter.
// Keep their permits in the blocking job, separate from snapshot permits so
// even an unsettled snapshot cannot block the copy needed to report its status.
pub(crate) async fn with_terminal_copy_budget<T: Send + 'static>(
    bytes: usize,
    work: impl FnOnce() -> T + Send + 'static,
) -> T {
    if bytes <= 64 * 1024 {
        return work();
    }
    let Ok(job) = TERMINAL_COPY_JOBS.acquire().await else {
        unreachable!("terminal copy jobs semaphore is never closed");
    };
    let Ok(bytes) = TERMINAL_COPY_BYTES
        .acquire_many(bytes.min(TERMINAL_COPY_BYTES_LIMIT) as u32)
        .await
    else {
        unreachable!("terminal copy bytes semaphore is never closed");
    };
    tokio::task::spawn_blocking(move || {
        let _permits = (job, bytes);
        work()
    })
    .await
    .unwrap_or_else(|error| panic!("terminal copy worker: {error:?}"))
}

pub(crate) async fn materialize_terminal_parts(
    event: Arc<CellEvent>,
    pending_yield: Option<Arc<Vec<OutputItem>>>,
) -> (CellEvent, Option<Vec<OutputItem>>) {
    let event = Arc::try_unwrap(event);
    let bytes = match &event {
        Ok(_) => 0,
        Err(shared) => cell_event_resident_bytes(shared),
    }
    .saturating_add(pending_yield.as_deref().map_or(0, output_items_resident_bytes));
    with_terminal_copy_budget(bytes, move || {
        (
            event.unwrap_or_else(Arc::unwrap_or_clone),
            pending_yield.map(Arc::unwrap_or_clone),
        )
    })
    .await
}

/// Owns all cells and shared state for one transport-neutral code-mode session.
pub(crate) struct SessionRuntime<D: SessionRuntimeDelegate> {
    inner: Arc<Inner<D>>,
    /// Set only on the session's owner, never on an observation's handle.
    closes_on_drop: bool,
}

struct Inner<D: SessionRuntimeDelegate> {
    // Cells snapshot keys but share immutable payloads; later commits cannot change their view.
    stored_values: Mutex<HashMap<String, StoredValue>>,
    preimages: crate::runtime::Preimages,
    // Serialize snapshot revisions without locking readers or the cell phase
    // during I/O. A blocking transaction keeps this guard after wait expiry.
    commit_gate: Arc<Mutex<()>>,
    durable_state: tokio::sync::OnceCell<Arc<snapshot::DurableState>>,
    restored_cell_ids: StdMutex<std::collections::HashSet<CellId>>,
    // Initialization excludes only snapshot/permit admission, never native
    // actor startup or execution. This closes the restore-versus-start race.
    state_admission: Arc<tokio::sync::RwLock<()>>,
    cells: Mutex<HashMap<CellId, CellHandle>>,
    terminal_cells: StdMutex<TerminalCellCache>,
    replay_bytes: Arc<Semaphore>,
    spill_jobs: Arc<Semaphore>,
    spill_bytes: Arc<Semaphore>,
    catalog: StdMutex<Option<CachedToolCatalog>>,
    active_cell_permits: Arc<Semaphore>,
    active_cell_capacity: usize,
    cell_tasks: TaskTracker,
    storage_tasks: TaskTracker,
    storage_admission: StdMutex<bool>,
    shutdown_token: CancellationToken,
    shutdown_cancellation: NestedCancellation,
    delegate: Arc<D>,
    task_failure_handler: Option<TaskFailureHandler>,
    cell_id_namespace: uuid::Uuid,
    next_cell_id: AtomicU64,
}

// Snapshot counters remain monotonic across restarts, while the incarnation
// makes even non-durable handles unambiguous across independent runtimes.
fn cell_id_sequence(id: &str) -> Option<u64> {
    let sequence = if let Some((namespace, sequence)) = id.split_once('/') {
        uuid::Uuid::parse_str(namespace).ok()?;
        sequence
    } else {
        id // Legacy snapshots used bare numeric identifiers.
    };
    sequence.parse().ok()
}

impl<D: SessionRuntimeDelegate> SessionRuntime<D> {
    pub(crate) fn new(delegate: Arc<D>) -> Self {
        Self::new_with_task_failure_handler(delegate, /*task_failure_handler*/ None)
    }

    pub(crate) fn new_with_task_failure_handler(
        delegate: Arc<D>,
        task_failure_handler: Option<TaskFailureHandler>,
    ) -> Self {
        crate::runtime::prewarm_runtime();
        let active_cell_capacity = std::thread::available_parallelism()
            .map(usize::from)
            .unwrap_or(2)
            .clamp(2, MAX_ACTIVE_CELLS);
        let shutdown_cancellation = NestedCancellation::new(CancellationToken::new());
        Self {
            inner: Arc::new(Inner {
                stored_values: Mutex::new(HashMap::new()),
                preimages: Default::default(),
                commit_gate: Arc::new(Mutex::new(())),
                durable_state: tokio::sync::OnceCell::new(),
                restored_cell_ids: StdMutex::new(std::collections::HashSet::new()),
                state_admission: Arc::new(tokio::sync::RwLock::new(())),
                cells: Mutex::new(HashMap::new()),
                terminal_cells: StdMutex::new(TerminalCellCache::default()),
                replay_bytes: Arc::new(Semaphore::new(TERMINAL_REPLAY_MAX_BYTES)),
                spill_jobs: Arc::new(Semaphore::new(TERMINAL_SPILL_JOBS)),
                spill_bytes: Arc::new(Semaphore::new(TERMINAL_SPILL_BYTES)),
                catalog: StdMutex::new(None),
                active_cell_permits: Arc::new(Semaphore::new(active_cell_capacity)),
                active_cell_capacity,
                cell_tasks: TaskTracker::new(),
                storage_tasks: TaskTracker::new(),
                storage_admission: StdMutex::new(true),
                shutdown_token: shutdown_cancellation.token().clone(),
                shutdown_cancellation,
                delegate,
                task_failure_handler,
                cell_id_namespace: uuid::Uuid::new_v4(),
                next_cell_id: AtomicU64::new(1),
            }),
            closes_on_drop: true,
        }
    }

    /// A handle an observation can keep without closing the session when it ends.
    fn observer(&self) -> Self {
        Self { inner: Arc::clone(&self.inner), closes_on_drop: false }
    }

    pub(crate) async fn execute(
        &self,
        mut request: CreateCellRequest,
        initial_observe_mode: ObserveMode,
    ) -> Result<StartedCell, Error> {
        if self.inner.shutdown_token.is_cancelled() {
            return Err(Error::ShuttingDown);
        }
        let persistence_notice = self
            .restore_durable_state(request.state_path.as_ref())
            .await?;
        if persistence_notice.is_some() {
            request.state_path = None;
        }
        let admission = self.inner.state_admission.read().await;
        let cell_id = self.allocate_cell_id()?;
        let initial_event = self
            .start_cell(cell_id.clone(), request, initial_observe_mode, admission)
            .await?;
        let initial_event: RuntimeEventFuture = Box::pin(async move {
            let mut event = initial_event.await?;
            if let Some(notice) = persistence_notice {
                let (CellEvent::Yielded { content_items }
                | CellEvent::ExplicitYield { content_items }
                | CellEvent::Completed { content_items, .. }
                | CellEvent::Terminated { content_items }) = &mut event;
                content_items.insert(
                    0,
                    OutputItem::Text {
                        text: notice.to_string(),
                    },
                );
            }
            Ok(event)
        });
        Ok(StartedCell {
            cell_id,
            initial_event,
        })
    }

    pub(crate) async fn begin_observe_releasable(
        &self,
        cell_id: &CellId,
        mode: ObserveMode,
        release: Option<CancellationToken>,
    ) -> Result<PendingEvent, Error> {
        let handle = self.inner.cells.lock().await.get(cell_id).cloned();
        let Some(handle) = handle else {
            return self.cached_terminal_observation(cell_id, release, true).await;
        };
        let runtime = self.observer();
        let cell_id = cell_id.clone();
        let observation = handle.observe(mode, release.clone());
        Ok(PendingEvent {
            event: Box::pin(async move {
                match observation.await {
                    Err(CellError::Closed) => {
                        runtime.wait_terminal_transfer(&handle, &cell_id, release.as_ref()).await?;
                        runtime.cached_terminal_observation(&cell_id, release, true)
                            .await?.event().await
                    }
                    result => result.map_err(|error| actor_error(&cell_id, error)),
                }
            }),
        })
    }

    pub(crate) async fn terminate(
        &self,
        cell_id: &CellId,
        cause: CancellationCause,
    ) -> Result<CellEvent, Error> {
        let handle = self.inner.cells.lock().await.get(cell_id).cloned();
        let Some(handle) = handle else {
            return self.cached_terminal_event(cell_id).await;
        };
        match handle.terminate(cause).await {
            Err(CellError::Closed) => {
                self.wait_terminal_transfer(&handle, cell_id, None).await?;
                self.cached_terminal_event(cell_id).await
            }
            result => result.map_err(|error| actor_error(cell_id, error)),
        }
    }

    pub(crate) async fn shutdown(&self) -> Result<(), Error> {
        self.begin_shutdown();
        // Taking the registry lock ensures every cell that passed the shutdown
        // check has registered its actor with the tracker before we wait.
        let cells = self.inner.cells.lock().await;
        self.inner.cell_tasks.close();
        drop(cells);
        self.inner.cell_tasks.wait().await;
        // Actors can create storage descendants during close. Fence those only
        // after the actor producers have joined, and fence public replay/restore
        // registration with the same lock before observing the storage drain.
        {
            let mut admission = self
                .inner
                .storage_admission
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *admission {
                *admission = false;
                // The actors are done creating spills; already-admitted
                // restore/publication can still install durable entries only.
                // The storage token on each spill also covers surviving replay
                // aliases and spill results whose observers timed out.
                let retired_spills = self
                    .inner
                    .terminal_cells
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take_spills();
                self.inner.spawn_spill_cleanup(retired_spills);
                self.inner.storage_tasks.close();
            }
        }
        tokio::time::timeout(SNAPSHOT_COMMIT_TIMEOUT, self.inner.storage_tasks.wait())
            .await.map_err(|_| Error::Runtime(
                "session storage cleanup is still owned and pending; snapshot relinquishment is unconfirmed".into()
            ))?;
        // A restore holds this guard until after publishing the OnceCell.
        // A storage-tracker drain alone can race that final synchronous step.
        let _initialization = self.inner.state_admission.write().await;
        if let Some(state) = self.inner.durable_state.get() {
            state.relinquish_lease();
        }
        Ok(())
    }

    async fn wait_terminal_transfer(
        &self,
        handle: &CellHandle,
        cell_id: &CellId,
        release: Option<&CancellationToken>,
    ) -> Result<(), Error> {
        tokio::select! {
            biased;
            _ = observation_release(release) => Err(actor_error(cell_id, CellError::ObservationReleased)),
            _ = self.inner.shutdown_token.cancelled() => Err(Error::ShuttingDown),
            result = handle.await_terminal_transfer() => result.map_err(|error| actor_error(cell_id, error)),
        }
    }

    async fn cached_terminal_event(&self, cell_id: &CellId) -> Result<CellEvent, Error> {
        self.cached_terminal_observation(cell_id, None, false)
            .await?
            .event()
            .await
    }

    pub(crate) async fn recovered_terminal_observation(
        &self,
        cell_id: &CellId,
        release: Option<CancellationToken>,
    ) -> Result<PendingEvent, Error> {
        // Only IDs restored from this snapshot may cross a host generation.
        // An absent snapshot must not alias a freshly executed, non-durable ID.
        if self.inner.durable_state.get().is_none()
            || !self.inner.restored_cell_ids.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner).contains(cell_id)
        {
            return Err(Error::MissingCell(cell_id.clone()));
        }
        self.cached_terminal_observation(cell_id, release, true).await
    }

    async fn cached_terminal_observation(
        &self,
        cell_id: &CellId,
        release: Option<CancellationToken>,
        observe_pending_yield: bool,
    ) -> Result<PendingEvent, Error> {
        let cached = self
            .inner
            .terminal_cells
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .lookup(cell_id);
        let (event, bytes) = match cached {
            Ok(cached) => cached,
            Err(error) => {
                // Volatile eviction is not loss of an exact, still-retained
                // durable receipt. Recovery never reruns the cell's effects.
                let Some(event) = self.inner.durable_state.get()
                    .and_then(|state| state.completed_cell(cell_id.as_str())) else {
                    return Err(error);
                };
                // Hold shared custody while awaiting replay-byte admission;
                // clone the terminal payload only after that permit is owned.
                let bytes = event.replay_bytes();
                (Arc::new(CachedCellEvent::Durable(event)), bytes)
            }
        };
        let runtime = self.observer();
        let cell_id = cell_id.clone();
        Ok(PendingEvent {
            event: Box::pin(async move {
                if release.as_ref().is_some_and(CancellationToken::is_cancelled) {
                    return Err(actor_error(&cell_id, CellError::ObservationReleased));
                }
                if runtime.inner.shutdown_token.is_cancelled() {
                    return Err(Error::ShuttingDown);
                }
                let take_yield = || runtime.inner.terminal_cells.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take_initial_yield(&cell_id);
                if observe_pending_yield
                    && let Some(content_items) = take_yield()
                {
                    return Ok(CellEvent::ExplicitYield { content_items });
                }
                let (event, _permit) = runtime.hydrate_terminal_event(
                    &cell_id, event, bytes, release.as_ref(),
                ).await?;
                Ok(if observe_pending_yield {
                    event
                } else {
                    crate::cell_actor::prepend_initial_yield(event, take_yield())
                })
            }),
        })
    }

    async fn hydrate_terminal_event(
        &self,
        cell_id: &CellId,
        event: Arc<CachedCellEvent>,
        bytes: usize,
        release: Option<&CancellationToken>,
    ) -> Result<(CellEvent, OwnedSemaphorePermit), Error> {
        let permit = tokio::select! {
            biased;
            _ = self.inner.shutdown_token.cancelled() => return Err(Error::ShuttingDown),
            _ = observation_release(release) => return Err(actor_error(cell_id, CellError::ObservationReleased)),
            permit = Arc::clone(&self.inner.replay_bytes).acquire_many_owned(bytes.clamp(1, TERMINAL_REPLAY_MAX_BYTES) as u32) =>
                permit.map_err(|_| Error::ShuttingDown)?,
        };
        // The blocking owner retains admission if its async waiter is dropped.
        // Successful hydration keeps it through the observation handoff, not
        // merely until the disk read completes.
        let (event, permit) = if matches!(event.as_ref(), CachedCellEvent::Inline(..) | CachedCellEvent::Durable(_))
            && bytes <= TERMINAL_CELL_CACHE_MAX_BYTES
        {
            (event.read(), permit)
        } else {
            let worker = self.inner.spawn_observed_storage(move || {
                let result = event.read();
                drop_cached_on_blocking_thread(event);
                (result, permit)
            })?;
            tokio::select! {
                biased;
                _ = observation_release(release) =>
                    return Err(actor_error(cell_id, CellError::ObservationReleased)),
                _ = self.inner.shutdown_token.cancelled() => return Err(Error::ShuttingDown),
                settled = worker => settled.map_err(|error| Error::Runtime(format!(
                    "terminal cell recovery failed: {error}; do not replay its effects"
                )))?,
            }
        };
        Ok((event?, permit))
    }

    fn allocate_cell_id(&self) -> Result<CellId, Error> {
        self.inner
            .next_cell_id
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |next_cell_id| {
                if self
                    .inner
                    .durable_state
                    .get()
                    .is_some_and(|state| next_cell_id >= state.cell_id_limit)
                {
                    return None;
                }
                next_cell_id.checked_add(1)
            })
            .map(|cell_id| CellId::new(format!("{}/{cell_id}", self.inner.cell_id_namespace)))
            .map_err(|_| Error::CellIdSpaceExhausted)
    }

    pub(crate) async fn restore_existing_durable_state(
        &self,
        path: &std::path::PathBuf,
    ) -> Result<(), Error> {
        if self.inner.durable_state.get().is_none()
            && !tokio::fs::try_exists(path)
                .await
                .map_err(|error| Error::Runtime(error.to_string()))?
        {
            return Ok(());
        }
        if let Some(reason) = self.restore_durable_state(Some(path)).await? {
            return Err(Error::Runtime(reason.into()));
        }
        Ok(())
    }

    async fn restore_durable_state(
        &self,
        path: Option<&std::path::PathBuf>,
    ) -> Result<Option<&'static str>, Error> {
        let Some(path) = path else { return Ok(None) };
        let selected_path = path.clone();
        let mut admission = if self.inner.durable_state.get().is_none() {
            Some(Arc::clone(&self.inner.state_admission).write_owned().await)
        } else {
            None
        };
        // Check under exclusive admission before opening (and reserving IDs in)
        // a durable snapshot. A new snapshot may promote quiescent memory;
        // an existing snapshot must never replace it.
        if self.inner.durable_state.get().is_none()
            && (self.inner.active_cell_permits.available_permits()
                != self.inner.active_cell_capacity
                || (!self.inner.stored_values.lock().await.is_empty()
                    && tokio::fs::try_exists(path)
                        .await
                        .map_err(|error| Error::Runtime(error.to_string()))?))
        {
            return Ok(Some(
                "Named-state persistence was not enabled: existing values or active cells must be preserved. This cell runs with in-memory state only; it is not durable across restart.",
            ));
        }
        let state = self.inner.durable_state.get_or_try_init(|| async {
            let initial_values = self.inner.stored_values.lock().await.clone();
            let minimum_cell_id = self.inner.next_cell_id.load(Ordering::Acquire);
            let owned_admission = admission.take();
            let storage_tasks = self.inner.storage_tasks.clone();
            let (state, restored, completed, returned_admission, _storage_owner) = self.inner.spawn_observed_storage(move || {
                // Keep admission through blocking publication even if the caller cancels.
                let admission = owned_admission;
                // Keep the restore tracked through cache installation and cleanup registration.
                let storage_owner = storage_tasks.token();
                let (state, restored) = snapshot::DurableState::open_with_values(selected_path, initial_values, minimum_cell_id)?;
                let completed = state.completed_cells().into_iter().map(|(id, event)| {
                    let bytes = event.retained_bytes();
                    (id, (Arc::new(CachedCellEvent::Durable(event)), bytes))
                }).collect::<Vec<_>>();
                Ok::<_, String>((state, restored, completed, admission, storage_owner))
            })?.await.map_err(|error| Error::Runtime(error.to_string()))?
                .map_err(Error::Runtime)?;
            // Keep exclusion until OnceCell has published the installed state.
            admission = returned_admission;
            let mut values = self.inner.stored_values.lock().await;
            let next_id = state.first_cell_id;
            let mut terminal = self.inner.terminal_cells.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let allocated_before = self.inner.next_cell_id.load(Ordering::Acquire);
            if completed.iter().any(|(id, _)| {
                // Modern identities are scoped by incarnation, not merely by
                // their suffix. Keep conservative overlap checks for legacy IDs.
                let same_namespace = id.split_once('/').is_none_or(|(namespace, _)| {
                    uuid::Uuid::parse_str(namespace).ok() == Some(self.inner.cell_id_namespace)
                });
                same_namespace && cell_id_sequence(id).is_some_and(|id| id < allocated_before)
            }) {
                return Err(Error::Runtime(
                    "durable cell IDs overlap cells already observed in this runtime; enable persistence before starting cells; no live state was replaced".into()
                ));
            }
            *self.inner.restored_cell_ids.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = completed.iter()
                .map(|(id, _)| CellId::new(id.clone())).collect();
            let mut retired_spills = Vec::new();
            for (id, event) in completed {
                terminal.insert_cached(CellId::new(id), event, &mut retired_spills);
            }
            self.inner.next_cell_id.fetch_max(next_id, Ordering::AcqRel);
            *values = restored;
            drop(terminal);
            drop(values);
            // Do not await between installing the values and publishing the OnceCell.
            self.inner.spawn_spill_cleanup(retired_spills);
            Ok(Arc::new(state))
        }).await?;
        if &state.path != path {
            return Err(Error::Runtime(
                "a runtime cannot switch named-state snapshot paths".into(),
            ));
        }
        Ok(None)
    }

    fn enabled_tool_catalog(
        &self,
        definitions: &Arc<[codex_code_mode_protocol::ToolDefinition]>,
    ) -> Result<Arc<crate::runtime::EnabledToolCatalog>, Error> {
        let cached_for_definitions = |cached: &Option<CachedToolCatalog>| {
            cached
                .as_ref()
                .filter(|(cached_definitions, _)| Arc::ptr_eq(cached_definitions, definitions))
                .map(|(_, catalog)| Arc::clone(catalog))
        };
        let hit = {
            let cached = self
                .inner
                .catalog
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            cached_for_definitions(&cached)
        };
        if let Some(catalog) = hit {
            return Ok(catalog);
        }

        let candidate = Arc::new(
            crate::runtime::EnabledToolCatalog::from_definitions(definitions)
                .map_err(Error::Runtime)?,
        );
        let retired = {
            let mut cached = self
                .inner
                .catalog
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Another admission may have built this exact snapshot first.
            // The guard drops before the losing candidate on this return.
            if let Some(catalog) = cached_for_definitions(&cached) {
                return Ok(catalog);
            }
            cached.replace((Arc::clone(definitions), Arc::clone(&candidate)))
        };
        drop(retired);
        Ok(candidate)
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "admission excludes restore until the value snapshot and active-cell permit are acquired; it is released before native startup"
    )]
    async fn start_cell(
        &self,
        cell_id: CellId,
        request: CreateCellRequest,
        initial_observe_mode: ObserveMode,
        admission: tokio::sync::RwLockReadGuard<'_, ()>,
    ) -> Result<RuntimeEventFuture, Error> {
        // Yielded cells retain their permits until they finish. Waiting here can
        // prevent the caller from ever issuing the wait/terminate that frees one.
        let stored_values = self.inner.stored_values.lock().await.clone();
        let catalog = self.enabled_tool_catalog(&request.enabled_tools)?;
        let input_bytes = stored_values.values().fold(
            request.source.len().saturating_add(catalog.input_bytes()),
            |bytes, value| bytes.saturating_add(value.bytes),
        );
        let slots = cell_admission_slots(input_bytes, self.inner.active_cell_capacity);
        let cell_permit = match Arc::clone(&self.inner.active_cell_permits)
            .try_acquire_many_owned(slots)
        {
            Ok(cell_permit) => cell_permit,
            Err(tokio::sync::TryAcquireError::Closed) => return Err(Error::ShuttingDown),
            Err(tokio::sync::TryAcquireError::NoPermits) => {
                let mut active = self
                    .inner
                    .cells
                    .lock()
                    .await
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>();
                active
                    .sort_by_key(|cell_id| cell_id_sequence(cell_id.as_str()).unwrap_or(u64::MAX));
                return Err(Error::ActiveCellLimit(active));
            }
        };
        let host = Arc::new(RuntimeCellHost {
            cell_id: cell_id.clone(),
            parent_tool_call_id: request.tool_call_id.clone(),
            snapshot: stored_values.clone(),
            inner: Arc::clone(&self.inner),
            cell_permit: Mutex::new(Some(cell_permit)),
        });
        drop(admission);
        let cell_state = Arc::new(CellState::with_cancellation(self.inner.shutdown_cancellation.child(self.inner.shutdown_token.child_token())));
        // Prepare outside the registry lock: native startup can take seconds and
        // must not block observing, terminating, or closing other cells.
        let (handle, initial_event, task, start_gate) = tokio::select! {
            biased;
            _ = self.inner.shutdown_token.cancelled() => return Err(Error::ShuttingDown),
            prepared = CellActor::prepare(
                request,
                catalog,
                stored_values,
                Arc::clone(&self.inner.preimages),
                host,
                initial_observe_mode,
                Arc::clone(&cell_state),
                self.inner.task_failure_handler.clone(),
            ) => prepared.map_err(Error::Runtime)?,
        };
        // Shutdown cancels its token before taking this lock, so a cell published
        // here is tracked before shutdown waits. Otherwise dropping the unspawned
        // task terminates its runtime and releases the permit.
        let mut cells = self.inner.cells.lock().await;
        if self.inner.shutdown_token.is_cancelled() {
            return Err(Error::ShuttingDown);
        }
        if cells.contains_key(&cell_id) {
            return Err(Error::DuplicateCell(cell_id));
        }
        cells.insert(cell_id.clone(), handle);
        let task = self.inner.cell_tasks.track_future(task);
        // The registry entry and tracking token must precede V8 evaluation.
        // If the runtime is already gone, drop the unspawned actor (and its
        // permit) so it cannot publish a terminal event for an unadmitted cell.
        if let Err(error) = start_gate.release() {
            cells.remove(&cell_id);
            return Err(Error::Runtime(error));
        }
        // Do not suspend between releasing the gate and returning admission.
        let task = tokio::spawn(task);
        {
            let task_failure_handler = self.inner.task_failure_handler.clone();
            let failed_cell_id = cell_id.clone();
            let inner = Arc::clone(&self.inner);
            self.inner.cell_tasks.spawn(async move {
                if let Err(err) = task.await {
                    inner.cells.lock().await.remove(&failed_cell_id);
                    cell_state.mark_close_failed();
                    tracing::error!(cell_id = %failed_cell_id, %err, "code-mode cell task failed");
                    if let Some(task_failure_handler) = task_failure_handler {
                        task_failure_handler(format!(
                            "code-mode cell {failed_cell_id} task failed: {err}"
                        ));
                    }
                }
            });
        }
        drop(cells);
        Ok(map_actor_event(cell_id, initial_event))
    }

    fn begin_shutdown(&self) {
        self.inner.shutdown_cancellation.cancel_with(codex_code_mode_protocol::CancellationCause::RuntimeShutdown);
        self.inner.cell_tasks.close();
    }
}

impl<D: SessionRuntimeDelegate> Drop for SessionRuntime<D> {
    fn drop(&mut self) {
        if self.closes_on_drop {
            self.begin_shutdown();
        }
    }
}

/// A cell admitted by [`SessionRuntime::execute`].
pub(crate) struct StartedCell {
    pub(crate) cell_id: CellId,
    initial_event: RuntimeEventFuture,
}

impl StartedCell {
    pub(crate) async fn initial_event(self) -> Result<CellEvent, Error> {
        self.initial_event.await
    }
}

/// An admitted observation that has not reached its requested frontier yet.
pub(crate) struct PendingEvent {
    event: RuntimeEventFuture,
}

impl PendingEvent {
    pub(crate) async fn event(self) -> Result<CellEvent, Error> {
        self.event.await
    }
}

struct RuntimeCellHost<D: SessionRuntimeDelegate> {
    cell_id: CellId,
    parent_tool_call_id: String,
    snapshot: HashMap<String, StoredValue>,
    inner: Arc<Inner<D>>,
    cell_permit: Mutex<Option<OwnedSemaphorePermit>>,
}

impl<D: SessionRuntimeDelegate> RuntimeCellHost<D> {
    fn admit_spill(&self, bytes: usize) -> Option<(OwnedSemaphorePermit, OwnedSemaphorePermit)> {
        let job = Arc::clone(&self.inner.spill_jobs).try_acquire_owned().ok()?;
        let weight = u32::try_from(bytes).ok()?;
        let bytes = Arc::clone(&self.inner.spill_bytes).try_acquire_many_owned(weight).ok()?;
        Some((job, bytes))
    }
}

// Owns the byte-accounting transition even if the close hook unwinds while
// calling its delegate. It never publishes over a newer receipt.
struct PendingTerminalSpill<'a, D: SessionRuntimeDelegate> {
    inner: &'a Inner<D>,
    cell_id: &'a CellId,
    inline: Arc<CachedCellEvent>,
    bytes: usize,
    settled: bool,
}

impl<D: SessionRuntimeDelegate> PendingTerminalSpill<'_, D> {
    fn finish(&mut self, replacement: (Arc<CachedCellEvent>, usize)) {
        let mut retired_spills = Vec::new();
        {
            let mut cache = self.inner.terminal_cells.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if cache.entry(self.cell_id).is_some_and(|entry| Arc::ptr_eq(&entry, &self.inline)) {
                cache.insert_cached(self.cell_id.clone(), replacement, &mut retired_spills);
            } else {
                retire_spill(replacement.0, &mut retired_spills);
            }
        }
        self.settled = true;
        self.inner.spawn_spill_cleanup(retired_spills);
    }
}

impl<D: SessionRuntimeDelegate> Drop for PendingTerminalSpill<'_, D> {
    fn drop(&mut self) {
        if !self.settled {
            self.finish((Arc::clone(&self.inline), self.bytes));
        }
    }
}

impl<D: SessionRuntimeDelegate> Drop for Inner<D> {
    fn drop(&mut self) {
        // A disconnect deadline can drop the session without completing the
        // orderly drain. The final owner still retires the cache as one batch.
        let retired_spills = self
            .terminal_cells
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_spills();
        self.spawn_spill_cleanup(retired_spills);
    }
}

impl<D: SessionRuntimeDelegate> Inner<D> {
    fn spawn_spill_cleanup(
        &self,
        retired_spills: Vec<Arc<CachedCellEvent>>,
    ) {
        let Some(first) = retired_spills.first() else { return };
        let CachedCellEvent::Spilled(Some(spill), ..) = first.as_ref() else {
            unreachable!("only live spills are retired");
        };
        let runtime = spill.runtime_handle();
        self.storage_tasks.spawn_blocking_on(
            move || retired_spills.into_iter().for_each(drop_cached_on_blocking_thread),
            &runtime,
        );
    }

    fn spawn_observed_storage<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<tokio::task::JoinHandle<T>, Error> {
        let admission = self
            .storage_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !*admission || self.shutdown_token.is_cancelled() {
            return Err(Error::ShuttingDown);
        }
        Ok(self.storage_tasks.spawn_blocking(work))
    }
}

impl<D: SessionRuntimeDelegate> CellHost for RuntimeCellHost<D> {
    async fn invoke_tool(
        &self,
        invocation: CellToolCall,
        cancellation: NestedCancellation,
    ) -> Result<JsonValue, String> {
        self.inner
            .delegate
            .invoke_tool(
                NestedToolCall {
                    cell_id: self.cell_id.clone(),
                    parent_tool_call_id: self.parent_tool_call_id.clone(),
                    runtime_tool_call_id: invocation.id,
                    causal_predecessors: invocation.causal_predecessors,
                    buffered_output_bytes: invocation.buffered_output_bytes,
                    tool_name: invocation.name,
                    tool_kind: invocation.kind,
                    input: invocation.input,
                    nested_deadline: invocation.deadline,
                },
                cancellation,
            )
            .await
    }

    async fn notify(
        &self,
        call_id: String,
        text: String,
        cancellation_token: CancellationToken,
    ) -> Result<(), String> {
        self.inner
            .delegate
            .notify(call_id, self.cell_id.clone(), text, cancellation_token)
            .await
    }

    fn nested_parent_joined(
        &self,
        runtime_tool_call_id: &str,
        suspended_at: Instant,
        resumed_at: Instant,
    ) {
        self.inner.delegate.nested_parent_joined(
            &self.cell_id,
            runtime_tool_call_id,
            suspended_at,
            resumed_at,
        );
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "the values guard is explicitly dropped before staging and publication awaits, then reacquired for atomic value/receipt commit; reassignment confuses lexical await analysis"
    )]
    async fn commit_completion(
        &self,
        stored_value_writes: HashMap<String, StoredValue>,
        event: CellEvent,
        pending_initial_yield_items: Option<Vec<OutputItem>>,
        cell_state: Arc<CellState>,
    ) -> CompletionCommit {
        // Read-only in-memory cells publish only their own terminal event. They
        // need neither transaction admission nor the shared stored-values lock.
        // Active-cell admission prevents enabling durability underneath a cell;
        // durable read-only cells still use the transaction path for their receipt.
        if stored_value_writes.is_empty() && self.inner.durable_state.get().is_none() {
            return cell_state.commit_completion_with_event(
                event,
                pending_initial_yield_items,
                |event| event,
            );
        }
        let cancellation_token = cell_state.cancellation_token();
        let deadline = tokio::time::Instant::now() + SNAPSHOT_COMMIT_TIMEOUT;
        let gate = tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => return CompletionCommit::Rejected(Arc::new(event)),
            gate = tokio::time::timeout_at(deadline, Arc::clone(&self.inner.commit_gate).lock_owned()) => {
                match gate {
                    Ok(gate) => gate,
                    Err(_) => return cell_state.commit_completion_with_event(event, pending_initial_yield_items,
                        |event| storage_failure_event(event, "snapshot commit admission timed out; no values committed".into())),
                }
            }
        };
        let mut stored_values = tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => {
                return CompletionCommit::Rejected(Arc::new(event));
            }
            stored_values = self.inner.stored_values.lock() => stored_values,
        };
        let writes_fit =
            stored_values_with_writes_within_limits(&stored_values, &stored_value_writes);
        // Shared serialized-payload identity detects ABA and equal-valued writes.
        let changed = |key: &String| match (stored_values.get(key), self.snapshot.get(key)) {
            (None, None) => false,
            (Some(current), Some(original)) => match (&current.serialized, &original.serialized) {
                (Some(current), Some(original)) => !Arc::ptr_eq(current, original),
                _ => true,
            },
            _ => true,
        };
        // All writes from a cell share its captured read set. Read-only cells
        // retain snapshot semantics; cells committing state reject stale reads.
        let mut conflicts = std::collections::BTreeMap::<&String, (bool, bool)>::new();
        for key in stored_value_writes.keys().filter(|key| changed(key)) {
            conflicts.entry(key).or_default().1 = true;
        }
        if let Some(write) = stored_value_writes.values().next() {
            match &write.read_dependencies {
                Some(reads) => {
                    for key in reads.iter().filter(|key| changed(key)) {
                        conflicts.entry(key).or_default().0 = true;
                    }
                }
                None => {
                    for key in stored_values
                        .keys()
                        .chain(self.snapshot.keys())
                        .filter(|key| changed(key))
                    {
                        conflicts.entry(key).or_default().0 = true;
                    }
                }
            }
        }
        let conflicting_write = conflicts.values().any(|(_, write)| *write);
        let conflicting_read = conflicts.values().any(|(read, _)| *read);
        let event = if conflicting_write || conflicting_read {
            let mut event = storage_failure_event(event, "code-mode store conflict: another cell changed a read or written key; no stored values from this cell were committed. Nested tool effects may already have occurred; do not replay the cell blindly.".into());
            if let CellEvent::Completed {
                error_text: Some(error),
                ..
            } = &mut event
                && let Ok(mut receipt) = serde_json::from_str::<JsonValue>(error)
            {
                receipt["conflicting_keys"] = serde_json::json!(
                    conflicts
                        .iter()
                        .take(16)
                        .map(|(key, (read, write))| {
                            serde_json::json!({"key": key.chars().take(128).collect::<String>(),
                        "key_truncated": key.chars().count() > 128, "read": read, "write": write})
                        })
                        .collect::<Vec<_>>()
                );
                receipt["omitted_conflicting_key_count"] =
                    serde_json::json!(conflicts.len().saturating_sub(16));
                *error = receipt.to_string();
            }
            event
        } else if writes_fit {
            event
        } else {
            storage_rejected_event(event)
        };
        let durable = self.inner.durable_state.get().cloned();
        let event = Arc::new(event);
        let pending_initial_yield_items = pending_initial_yield_items.map(Arc::new);
        let staged = if let Some(durable) = durable.clone() {
            let values = stored_values.clone();
            let writes = if writes_fit && !conflicting_write && !conflicting_read {
                stored_value_writes.clone()
            } else {
                HashMap::new()
            };
            // A rejected transaction is still a completed cell with a
            // recovery receipt. Retain it without committing its writes.
            let call_id = self.parent_tool_call_id.clone();
            let cell_id = self.cell_id.to_string();
            drop(stored_values);
            let copy_bytes = cell_event_resident_bytes(&event).saturating_mul(2)
                .saturating_add(
                    pending_initial_yield_items.as_deref().map_or(0, output_items_resident_bytes)
                ).clamp(1, SNAPSHOT_PREP_BYTES_LIMIT) as u32;
            let prepare = async {
                let Ok(jobs) = SNAPSHOT_PREP_JOBS.acquire().await else {
                    unreachable!("static preparation slots are never closed");
                };
                let Ok(bytes) = SNAPSHOT_PREP_BYTES.acquire_many(copy_bytes).await else {
                    unreachable!("static preparation bytes are never closed");
                };
                (jobs, bytes)
            };
            let permits = tokio::select! {
                biased;
                _ = cancellation_token.cancelled() => {
                    return CompletionCommit::Rejected(event);
                }
                permits = tokio::time::timeout_at(deadline, prepare) => match permits {
                    Ok(permits) => permits,
                    Err(_) => {
                        let (event, pending_yield) =
                            materialize_terminal_parts(event, pending_initial_yield_items).await;
                        return cell_state.commit_completion_with_event(
                            event, pending_yield, snapshot_precommit_timeout,
                        );
                    }
                },
            };
            let stage_event = Arc::clone(&event);
            let stage_yield = pending_initial_yield_items.clone();
            let storage_owner = self.inner.storage_tasks.token();
            let staging = self.inner.storage_tasks.spawn_blocking(move || {
                // Hold the permits through copying and stage even if the async
                // waiter times out. With no initial yield the durable event
                // and the successful live event share the same allocation.
                let receipt = match stage_yield {
                    Some(items) => Arc::new(crate::cell_actor::prepend_initial_yield(
                        stage_event.as_ref().clone(), Some(Arc::unwrap_or_clone(items)),
                    )),
                    None => Arc::clone(&stage_event),
                };
                let staged = durable.stage(call_id, values, cell_id, receipt, writes)
                    .map(|staged| {
                        let pending = storage_failure_event_with_status(
                            stage_event.as_ref().clone(),
                            "snapshot publication is owned and pending; durability is unconfirmed".into(),
                            "unknown",
                        );
                        let timeout_error = match stage_event.as_ref() {
                            CellEvent::Completed { error_text, .. } => {
                                let timeout = snapshot_precommit_timeout(CellEvent::Completed {
                                    content_items: Vec::new(),
                                    error_text: error_text.clone(),
                                    output_loss: None,
                                });
                                match timeout {
                                    CellEvent::Completed { error_text, .. } => error_text,
                                    _ => unreachable!("completion annotation preserves event kind"),
                                }
                            }
                            _ => None,
                        };
                        (staged, (pending, timeout_error), permits)
                    });
                (gate, staged, storage_owner)
            });
            let staged = tokio::select! {
                biased;
                _ = cancellation_token.cancelled() => {
                    return CompletionCommit::Rejected(event);
                }
                staged = tokio::time::timeout_at(deadline, staging) => staged,
            };
            let (gate, staged, pending, permits, storage_owner) = match staged {
                Ok(Ok((gate, Ok((staged, pending, permits)), owner))) =>
                    (gate, staged, pending, permits, owner),
                result => {
                    let reason = match result {
                        Ok(Ok((_, Err(error), _))) => error,
                        Ok(Err(error)) => error.to_string(),
                        Err(_) => {
                            "deadline expired; staged files remain owned and cannot publish".into()
                        }
                        Ok(Ok((_, Ok(_), _))) => unreachable!(),
                    };
                    let (event, pending_yield) =
                        materialize_terminal_parts(event, pending_initial_yield_items).await;
                    return cell_state.commit_completion_with_event(
                        event,
                        pending_yield,
                        |event| {
                            storage_failure_event(
                                event,
                                format!("snapshot staging failed: {reason}"),
                            )
                        },
                    );
                }
            };
            let values = tokio::select! {
                biased;
                _ = cancellation_token.cancelled() => None,
                _ = tokio::time::sleep_until(deadline) => None,
                values = self.inner.stored_values.lock() => Some(values),
            };
            let Some(values) = values else {
                self.inner
                    .storage_tasks
                    .spawn_blocking(move || drop((gate, staged, pending, permits, storage_owner)));
                let (event, pending_yield) =
                    materialize_terminal_parts(event, pending_initial_yield_items).await;
                return cell_state.commit_completion_with_event(
                    event, pending_yield, snapshot_precommit_timeout,
                );
            };
            stored_values = values;
            Some((gate, staged, pending, permits, storage_owner))
        } else {
            drop(gate);
            None
        };
        let mut staged = staged.map(|(gate, staged, pending, permits, owner)| {
            (gate, staged, Some(pending), permits, owner)
        });
        let completed = staged.as_ref().map(|_| Arc::clone(&event));
        let mut publication_admitted = false;
        let commit = cell_state.commit_shared_completion(
            event, pending_initial_yield_items.map(Arc::unwrap_or_clone), |event| {
                // Check inside the phase barrier: staging and lock readiness
                // do not authorize a durable commit after its deadline.
                if staged.is_some() && tokio::time::Instant::now() >= deadline {
                    let (mut pending, timeout_error) = staged.as_mut()
                        .and_then(|(_, _, prepared, _, _)| prepared.take())
                        .unwrap_or_else(|| unreachable!("durable staging prepared the provisional event"));
                    if let CellEvent::Completed { error_text, .. } = &mut pending {
                        *error_text = timeout_error;
                    }
                    return Arc::new(pending);
                }
                publication_admitted = staged.is_some();
                if writes_fit && !conflicting_write && !conflicting_read {
                    crate::runtime::apply_stored_value_writes(
                        &mut stored_values,
                        stored_value_writes,
                    );
                }
                if let Some((_, _, pending, _, _)) = staged.as_mut() {
                    let (pending, _) = pending.take()
                        .unwrap_or_else(|| unreachable!("durable staging prepared the provisional event"));
                    Arc::new(pending)
                } else {
                    event
                }
            });
        drop(stored_values);
        if let (Some(durable), Some((gate, staged, pending, permits, storage_owner)), Some(completed)) =
            (durable, staged, completed)
        {
            if !publication_admitted {
                // Cancellation or expiry before the decision cannot publish.
                // Temporary-file cleanup is I/O too.
                self.inner
                    .storage_tasks
                    .spawn_blocking(move || drop((gate, staged, pending, permits, storage_owner)));
                return commit;
            }
            // The atomic decision has been made. Never label a later publication
            // cancelled: termination and timeout observe an uncertain receipt.
            let inner = Arc::clone(&self.inner);
            let cell_id = self.cell_id.clone();
            let publication = self.inner.storage_tasks.spawn_blocking(move || {
                let (_storage_owner, _permits) = (storage_owner, permits);
                let result = durable.publish(staged);
                let event = match &result {
                    Ok(()) => completed,
                    Err(error) => Arc::new(storage_failure_event_with_status(
                        Arc::unwrap_or_clone(completed),
                        format!("snapshot publication failed: {error}; in-memory values remain committed"), "unknown",
                    )),
                };
                // Settlement owns refinement, even after the observation deadline.
                // No timed-out waiter may subsequently overwrite this receipt.
                let inline_bytes = cell_event_resident_bytes(&event);
                cell_state.refine_completion(Arc::clone(&event));
                let mut retired_spills = Vec::new();
                {
                    let mut cache = inner.terminal_cells.lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if cache.entry(&cell_id).is_some() {
                        let refined = if result.is_ok() && !cell_state.snapshot_has_initial_yield()
                            && let Some(durable) = durable.completed_cell(cell_id.as_str())
                        {
                            let bytes = durable.retained_bytes();
                            (Arc::new(CachedCellEvent::Durable(durable)), bytes)
                        } else {
                            (Arc::new(CachedCellEvent::Inline(event, inline_bytes)), inline_bytes)
                        };
                        cache.insert_cached(cell_id, refined, &mut retired_spills);
                    }
                }
                drop(gate);
                retired_spills.into_iter().for_each(drop_cached_on_blocking_thread);
                result
            });
            // Timeout leaves the already-published unknown receipt in place;
            // the blocking owner retains the gate and reconciles on settlement.
            let _ = tokio::time::timeout_at(deadline, publication).await;
        }
        commit
    }

    async fn closed(&self, state: &CellState) -> Option<Arc<CellEvent>> {
        let mut event = state.shared_terminal_event();
        let mut finalized_termination = None;
        // Nested callbacks have settled before this hook. Retain cancellation
        // evidence, but snapshot only committed values, never this cell's writes.
        if let Some(terminal) = &event
            && matches!(terminal.as_ref(), CellEvent::Terminated { .. })
            && let Some(durable) = self.inner.durable_state.get().cloned()
        {
            let deadline = tokio::time::Instant::now() + TERMINAL_SPILL_TIMEOUT;
            let admission = async {
                let gate = Arc::clone(&self.inner.commit_gate).lock_owned().await;
                let values = self.inner.stored_values.lock().await.clone();
                (gate, values)
            };
            let result = match tokio::time::timeout_at(deadline, admission).await {
                Ok((gate, values)) if tokio::time::Instant::now() < deadline => {
                    let call_id = self.parent_tool_call_id.clone();
                    let cell_id = self.cell_id.to_string();
                    let terminal = Arc::clone(terminal);
                    let publication = self.inner.storage_tasks.spawn_blocking(move || {
                        let _gate = gate;
                        let expired = || "snapshot publication deadline expired before commit".into();
                        if tokio::time::Instant::now() >= deadline {
                            return Err(expired());
                        }
                        let staged = durable.stage(call_id, values, cell_id, terminal, HashMap::new())?;
                        // Gate custody permits staging, not publication. Once
                        // this decision passes, the blocking owner must settle.
                        if tokio::time::Instant::now() >= deadline {
                            return Err(expired());
                        }
                        durable.publish(staged)
                    });
                    match tokio::time::timeout_at(deadline, publication).await {
                        Ok(Ok(result)) => result,
                        result => Err(format!("{result:?}")),
                    }
                }
                _ => Err(
                    "snapshot publication admission expired; no publisher was started".to_string(),
                ),
            };
            if let Err(reason) = result {
                // Only a changed termination receipt must go back to the actor.
                // Its active permit still bounds outstanding close preparations.
                let Some(original) = event.take() else {
                    unreachable!("termination has a receipt");
                };
                let prep = {
                    let original = Arc::clone(&original);
                    self.inner.storage_tasks.spawn_blocking(move || {
                        let mut annotated = original.as_ref().clone();
                        if let CellEvent::Terminated { content_items } = &mut annotated {
                            content_items.push(OutputItem::Text { text: format!(
                                "Termination receipt durability is unconfirmed ({reason}); do not replay external effects."
                            ) });
                        }
                        Arc::new(annotated)
                    })
                };
                match prep.await {
                    Ok(receipt) => {
                        finalized_termination = Some(Arc::clone(&receipt));
                        event = Some(receipt);
                    }
                    Err(error) => {
                        tracing::error!(%error, "termination receipt preparation failed");
                        event = Some(original);
                    }
                }
            }
        }
        // Pending spills share the live receipt and are charged against separate
        // job and byte admission. Do not evict old receipts for temporary bytes.
        let pending_yield_items = state.take_terminal_yield().await;
        let mut pending_spill = None;
        let mut durability_confirmed = false;
        let mut retired_spills = Vec::new();
        {
            let mut cells = self.inner.cells.lock().await;
            if cells.remove(&self.cell_id).is_none() {
                return finalized_termination;
            }
            if event.is_some() {
                let mut terminal = self
                    .inner
                    .terminal_cells
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                // Prefer confirmation if publication settled during transfer;
                // otherwise the publisher may replace the inline receipt later.
                // Snapshot recovery stores an unobserved yield attached to
                // completion. Live replay keeps the two observation boundaries.
                let candidate = if !state.snapshot_has_initial_yield()
                    && let Some(completed) = self.inner.durable_state.get()
                        .and_then(|durable| durable.completed_cell(self.cell_id.as_str()))
                {
                    durability_confirmed = true;
                    let bytes = completed.retained_bytes();
                    Some((Arc::new(CachedCellEvent::Durable(completed)), bytes))
                } else {
                    let inline = match event {
                        Some(ref fallback) if matches!(fallback.as_ref(), CellEvent::Completed { .. }) =>
                            state.shared_terminal_event().or(event),
                        _ => event,
                    };
                    inline.map(|event| {
                        let bytes = cell_event_resident_bytes(&event);
                        let inline = Arc::new(CachedCellEvent::Inline(event, bytes));
                        if let Some(admission) = (bytes > TERMINAL_CELL_CACHE_MAX_BYTES)
                            .then(|| self.admit_spill(bytes)).flatten()
                        {
                            pending_spill = Some((Arc::clone(&inline), bytes, admission));
                            (inline, 0)
                        } else {
                            (inline, bytes)
                        }
                    })
                };
                if let Some(candidate) = candidate {
                    if let Some(items) = pending_yield_items {
                        terminal.retain_initial_yield(self.cell_id.clone(), items);
                    }
                    terminal.insert_cached(self.cell_id.clone(), candidate, &mut retired_spills);
                }
            }
        }
        state.mark_terminal_transferred();
        let pending_spill = pending_spill.map(|(inline, bytes, admission)| (
            PendingTerminalSpill {
                inner: &self.inner,
                cell_id: &self.cell_id,
                inline,
                bytes,
                settled: false,
            },
            admission,
        ));
        if durability_confirmed {
            finalized_termination = None;
        }
        self.cell_permit.lock().await.take();
        self.inner.spawn_spill_cleanup(retired_spills);
        self.inner.delegate.cell_closed(&self.cell_id);
        if let Some((mut pending, admission)) = pending_spill {
            let source = Arc::clone(&pending.inline);
            let bytes = pending.bytes;
            let storage_tasks = self.inner.storage_tasks.clone();
            let byte_budget = Arc::clone(&self.inner.spill_bytes);
            let spill = self.inner.storage_tasks.spawn_blocking(move || {
                (source.spill(&storage_tasks, &byte_budget), admission)
            });
            let settled = tokio::time::timeout(TERMINAL_SPILL_TIMEOUT, spill).await;
            let replacement = match &settled {
                Ok(Ok((Ok(Some(spilled)), _))) => (Arc::clone(spilled), 0),
                Ok(Ok((Err(error), _))) => {
                    tracing::warn!(%error, bytes, "terminal cache spill failed; retaining inline");
                    (Arc::clone(&pending.inline), bytes)
                }
                _ => (Arc::clone(&pending.inline), bytes),
            };
            // A timed-out worker owns cleanup, not cache publication. Keep any
            // returned admission until the pending entry settles.
            pending.finish(replacement);
        }
        finalized_termination
    }
}

fn snapshot_precommit_timeout(event: CellEvent) -> CellEvent {
    storage_failure_event(
        event,
        "snapshot commit deadline expired; no values committed".into(),
    )
}

fn storage_rejected_event(event: CellEvent) -> CellEvent {
    storage_failure_event(event, stored_value_limit_message())
}

fn storage_failure_event(event: CellEvent, limit_error: String) -> CellEvent {
    storage_failure_event_with_status(event, limit_error, "rejected")
}

fn storage_failure_event_with_status(
    event: CellEvent,
    limit_error: String,
    status: &str,
) -> CellEvent {
    match event {
        CellEvent::Completed {
            content_items,
            error_text,
            output_loss,
        } => {
            let recovery = if status == "rejected" {
                "inspect retained nested call receipts; recompute only the rejected named-state transaction"
            } else {
                "inspect current named state and retained nested call receipts; durability is unconfirmed, so do not assume a rejected transaction or replay the cell"
            };
            // This is a rejected local transaction, not rollback of nested
            // tools, or an uncertain durable publication of committed values.
            // Preserve the distinction across both session transports.
            let error_text = Some(serde_json::json!({
                "kind": "code_mode_store_commit_failure",
                "version": 1,
                "store_commit": status,
                "message": limit_error,
                "script_error": error_text,
                "external_effects_rolled_back": false,
                "automatic_replay_allowed": false,
                "recovery": recovery,
            }).to_string());
            CellEvent::Completed {
                content_items,
                error_text,
                output_loss,
            }
        }
        event => event,
    }
}

fn map_actor_event(cell_id: CellId, event: CellEventFuture) -> RuntimeEventFuture {
    Box::pin(async move { event.await.map_err(|error| actor_error(&cell_id, error)) })
}

fn actor_error(cell_id: &CellId, error: CellError) -> Error {
    match error {
        CellError::Busy => Error::BusyObserver(cell_id.clone()),
        CellError::AlreadyTerminating => Error::AlreadyTerminating(cell_id.clone()),
        CellError::Closed => Error::ClosedCell(cell_id.clone()),
        CellError::ObservationReleased => Error::Runtime("code-mode request cancelled".to_string()),
        CellError::CleanupFailed => Error::Runtime(format!(
            "code-mode cell {cell_id} cleanup failed; external effects must not be replayed"
        )),
    }
}
