//! Owns the cells, stored values and replayable results of one session.

mod cell_host;
pub(crate) use cell_host::quota_rejection;
mod contract;
mod snapshot;
mod terminal;

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use codex_code_mode_protocol::CancellationCause;
use codex_code_mode_protocol::NestedCancellation;
use tokio::sync::Mutex;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

pub(crate) use self::contract::CellEvent;
pub(crate) use self::contract::CellId;
pub(crate) use self::contract::CreateCellRequest;
pub(crate) use self::contract::Error;
pub(crate) use self::contract::ImageDetail;
pub(crate) use self::contract::NestedToolCall;
pub(crate) use self::contract::ObserveMode;
pub(crate) use self::contract::OutputItem;
pub(crate) use self::contract::SessionRuntimeDelegate;
pub(crate) use self::contract::ToolKind;
pub(crate) use self::contract::TerminalState;
pub(crate) use self::contract::ToolName;
pub(crate) use self::contract::unavailable_result;
use self::terminal::CachedCellEvent;
use self::terminal::TERMINAL_REPLAY_MAX_BYTES;
use self::terminal::TerminalCellCache;
pub(crate) use self::terminal::materialize_terminal_parts;
pub(crate) use self::terminal::output_items_resident_bytes;
pub(crate) use self::terminal::with_terminal_copy_budget;
use crate::TaskFailureHandler;
use crate::cell_actor::CellActor;
use crate::cell_actor::CellError;
use crate::cell_actor::CellEventFuture;
use crate::cell_actor::CellHandle;
use crate::cell_actor::CellState;
use crate::runtime::StoredValue;

const PERSISTENCE_NOT_ENABLED: &str =
    "Named-state persistence was not enabled: existing values or active cells must be preserved. This cell runs with in-memory state only; it is not durable across restart.";
const DURABLE_CELL_IDS_OVERLAP: &str =
    "the saved state holds cell IDs this runtime already used, so it was not loaded and live values are unchanged; to run without the saved state start the cell with // @exec: {\"persist\": false}";

type RuntimeEventFuture = Pin<Box<dyn Future<Output = Result<CellEvent, Error>> + Send + 'static>>;
type CachedToolCatalog = (
    Arc<[codex_code_mode_protocol::ToolDefinition]>,
    Arc<crate::runtime::EnabledToolCatalog>,
);
const TRACE_TARGET: &str = module_path!();
pub(crate) use codex_code_mode_protocol::REQUEST_CANCELLED;
const MAX_ACTIVE_CELLS: usize = 8;
const CELL_INPUT_BYTES_PER_SLOT: usize = 2 * 1024 * 1024;
const TERMINAL_SPILL_JOBS: usize = 2;
const TERMINAL_SPILL_BYTES: usize = 128 * 1024 * 1024;
const SNAPSHOT_COMMIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

fn cell_admission_slots(input_bytes: usize, capacity: usize) -> u32 {
    // Charge known input pressure, not a model's claimed workload or an
    // estimate of JS execution time. Retain a hard isolate-count ceiling.
    (1 + input_bytes / CELL_INPUT_BYTES_PER_SLOT).min(capacity) as u32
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
    task_failure_handler: TaskFailureHandler,
    cell_id_namespace: uuid::Uuid,
    next_cell_id: AtomicU64,
}

// Snapshot counters remain monotonic across restarts, while the incarnation
// makes even non-durable handles unambiguous across independent runtimes.
fn cell_id_sequence(id: &str) -> Option<u64> {
    let (namespace, sequence) = id.split_once('/')?;
    uuid::Uuid::parse_str(namespace).ok()?;
    sequence.parse().ok()
}

impl<D: SessionRuntimeDelegate> SessionRuntime<D> {
    pub(crate) fn new(delegate: Arc<D>, task_failure_handler: TaskFailureHandler) -> Self {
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
    pub(crate) fn observer(&self) -> Self {
        Self { inner: Arc::clone(&self.inner), closes_on_drop: false }
    }

    /// The committed keys, newest first. Keys of unusual length only count.
    pub(crate) async fn stored_keys(&self) -> codex_code_mode_protocol::StoredKeys {
        const MAX_NAMED: usize = 40;
        const MAX_KEY_BYTES: usize = 120;
        let values = self.inner.stored_values.lock().await;
        let mut named = values.iter()
            .filter(|(key, _)| key.len() <= MAX_KEY_BYTES)
            .map(|(key, value)| (std::cmp::Reverse(producer_order(value)), key, value.bytes))
            .collect::<Vec<_>>();
        named.sort_unstable();
        named.truncate(MAX_NAMED);
        codex_code_mode_protocol::StoredKeys {
            total: values.len(),
            newest: named.into_iter()
                .map(|(_, key, bytes)| codex_code_mode_protocol::StoredKey { key: key.clone(), bytes })
                .collect(),
        }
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
        release: CancellationToken,
    ) -> Result<PendingEvent, Error> {
        let handle = self.inner.cells.lock().await.get(cell_id).cloned();
        let Some(handle) = handle else {
            return self.cached_terminal_observation(cell_id, Some(release), true).await;
        };
        let runtime = self.observer();
        let cell_id = cell_id.clone();
        let observation = handle.observe(mode, release.clone());
        Ok(PendingEvent {
            event: Box::pin(async move {
                match observation.await {
                    Err(CellError::Closed) => {
                        runtime.wait_terminal_transfer(&handle, &cell_id, Some(&release)).await?;
                        runtime.cached_terminal_observation(&cell_id, Some(release), true)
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
                PERSISTENCE_NOT_ENABLED,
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
                // Identities are scoped by incarnation, not merely by their suffix.
                let same_namespace = id.split_once('/').is_some_and(|(namespace, _)| {
                    uuid::Uuid::parse_str(namespace).ok() == Some(self.inner.cell_id_namespace)
                });
                same_namespace && cell_id_sequence(id).is_some_and(|id| id < allocated_before)
            }) {
                return Err(Error::Runtime(
                    DURABLE_CELL_IDS_OVERLAP.into()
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
                    task_failure_handler(format!(
                        "code-mode cell {failed_cell_id} task failed: {err}"
                    ));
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

fn map_actor_event(cell_id: CellId, event: CellEventFuture) -> RuntimeEventFuture {
    Box::pin(async move { event.await.map_err(|error| actor_error(&cell_id, error)) })
}

fn actor_error(cell_id: &CellId, error: CellError) -> Error {
    match error {
        CellError::Busy => Error::BusyObserver(cell_id.clone()),
        CellError::AlreadyTerminating => Error::AlreadyTerminating(cell_id.clone()),
        CellError::Closed => Error::ClosedCell(cell_id.clone()),
        CellError::ObservationReleased => Error::Runtime(REQUEST_CANCELLED.to_string()),
        CellError::CleanupFailed => Error::Runtime(format!(
            "code-mode cell {cell_id} cleanup failed; external effects must not be replayed"
        )),
    }
}

/// Cell IDs of one session count up, also after a restart.
fn producer_order(value: &StoredValue) -> u64 {
    let cell = value.producer_cell.as_deref().unwrap_or_default();
    cell.rsplit('/').next().and_then(|number| number.parse().ok()).unwrap_or_default()
}
