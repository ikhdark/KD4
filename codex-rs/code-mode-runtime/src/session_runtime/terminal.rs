use std::collections::HashMap;
use std::collections::VecDeque;
use std::io::BufReader;
use std::io::BufWriter;
use std::io::Write;
use std::sync::Arc;

use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tokio_util::task::task_tracker::TaskTrackerToken;

use super::CellEvent;
use super::CellId;
use super::Error;
use super::Inner;
use super::OutputItem;
use super::PendingEvent;
use super::SessionRuntime;
use super::SessionRuntimeDelegate;
use super::TerminalState;
use super::actor_error;
use super::snapshot;
use crate::cell_actor::CellError;
use crate::cell_actor::CellHandle;

pub(super) const TERMINAL_CELL_CACHE_CAPACITY: usize = 256;
/// Output retained for re-observing delivered terminal events, matching the
/// session's stored-value budget. Oversized events spill to owned temporary files.
pub(super) const TERMINAL_CELL_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;
pub(super) const TERMINAL_REPLAY_MAX_BYTES: usize = 128 * 1024 * 1024;
const TERMINAL_COPY_BYTES_LIMIT: usize = 256 * 1024 * 1024;
const NO_REPLAY: &str = "do not replay its effects";
static TERMINAL_COPY_BYTES: Semaphore = Semaphore::const_new(TERMINAL_COPY_BYTES_LIMIT);
static TERMINAL_COPY_JOBS: Semaphore = Semaphore::const_new(4);

#[derive(Default)]
pub(super) struct TerminalCellCache {
    events: HashMap<CellId, (Arc<CachedCellEvent>, usize)>,
    pending_yields: HashMap<CellId, (Vec<OutputItem>, usize)>,
    order: VecDeque<CellId>,
    retained_bytes: usize,
    // Bounded lifecycle evidence only, never inferred from allocated IDs.
    expired: VecDeque<(CellId, TerminalState)>,
}

pub(super) enum CachedCellEvent {
    Inline(Arc<CellEvent>, usize),
    Durable(Arc<snapshot::CompletedSnapshotEvent>),
    // Lifecycle survives payload eviction without reopening the spill under a lock.
    Spilled(Option<TerminalSpill>, usize, TerminalState),
}

pub(super) struct TerminalSpill {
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
    pub(super) fn spill(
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
            Self::Spilled(Some(spill), _, terminal_state) => spill.file().reopen()
                .map_err(|error| {
                    let state = match terminal_state {
                        TerminalState::Completed => "completed",
                        TerminalState::Interrupted => "was interrupted",
                        TerminalState::Unknown => "ended",
                    };
                    Error::Runtime(format!(
                        "terminal cell result is unavailable: {error}; the cell {state}; {NO_REPLAY}"
                    ))
                })
                .and_then(|file| serde_json::from_reader(BufReader::new(file)).map_err(|error| Error::Runtime(
                    format!("terminal cell result cannot be decoded: {error}; {NO_REPLAY}")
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
                Some((_, terminal_state)) => Error::ExpiredResult {
                    cell_id: cell_id.clone(),
                    terminal_state: *terminal_state,
                },
                None => Error::MissingCell(cell_id.clone()),
            })
    }

    pub(super) fn retain_initial_yield(&mut self, cell_id: CellId, items: Vec<OutputItem>) {
        let bytes = output_items_resident_bytes(&items);
        self.retained_bytes = self.retained_bytes.saturating_add(bytes);
        self.pending_yields.insert(cell_id, (items, bytes));
    }

    fn take_initial_yield(&mut self, cell_id: &CellId) -> Option<Vec<OutputItem>> {
        let (items, bytes) = self.pending_yields.remove(cell_id)?;
        self.retained_bytes = self.retained_bytes.saturating_sub(bytes);
        Some(items)
    }

    pub(super) fn entry(&self, cell_id: &CellId) -> Option<Arc<CachedCellEvent>> {
        self.events.get(cell_id).map(|(event, _)| Arc::clone(event))
    }

    pub(super) fn take_spills(&mut self) -> Vec<Arc<CachedCellEvent>> {
        let mut retired = Vec::new();
        for (event, _) in self.events.values_mut() {
            if let CachedCellEvent::Spilled(Some(_), bytes, terminal_state) = event.as_ref() {
                // Keep the shutdown lookup and lifecycle result for this ID.
                let marker = Arc::new(CachedCellEvent::Spilled(None, *bytes, *terminal_state));
                retired.push(std::mem::replace(event, marker));
            }
        }
        retired
    }

    // Move spilled files out of the cache so their final drop cannot unlink
    // while the caller holds the cache or cell-registry lock.
    pub(super) fn insert_cached(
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
                let terminal_state = match event.as_ref() {
                    CachedCellEvent::Inline(event, _) => terminal_completion(event),
                    CachedCellEvent::Durable(event) => event.completion(),
                    CachedCellEvent::Spilled(_, _, terminal_state) => *terminal_state,
                };
                if terminal_state != TerminalState::Unknown {
                    self.expired.push_back((expired, terminal_state));
                }
                while self.expired.len() > TERMINAL_CELL_CACHE_CAPACITY {
                    self.expired.pop_front();
                }
                retire_spill(event, retired_spills);
            }
        }
    }
}

pub(super) fn retire_spill(event: Arc<CachedCellEvent>, retired_spills: &mut Vec<Arc<CachedCellEvent>>) {
    if matches!(event.as_ref(), CachedCellEvent::Spilled(Some(_), ..)) {
        retired_spills.push(event);
    }
}

pub(super) fn drop_cached_on_blocking_thread(event: Arc<CachedCellEvent>) {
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

pub(super) fn terminal_completion(event: &CellEvent) -> TerminalState {
    match event {
        CellEvent::Completed { .. } => TerminalState::Completed,
        CellEvent::Terminated { .. } => TerminalState::Interrupted,
        CellEvent::Yielded { .. } | CellEvent::ExplicitYield { .. } => TerminalState::Unknown,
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

pub(super) fn cell_event_resident_bytes(event: &CellEvent) -> usize {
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

impl<D: SessionRuntimeDelegate> SessionRuntime<D> {
    pub(super) async fn wait_terminal_transfer(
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

    pub(super) async fn cached_terminal_event(&self, cell_id: &CellId) -> Result<CellEvent, Error> {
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

    pub(super) async fn cached_terminal_observation(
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
                    "terminal cell recovery failed: {error}; {NO_REPLAY}"
                )))?,
            }
        };
        Ok((event?, permit))
    }
}

impl<D: SessionRuntimeDelegate> Inner<D> {
    pub(super) fn spawn_spill_cleanup(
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
}
