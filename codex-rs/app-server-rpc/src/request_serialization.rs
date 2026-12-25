use std::collections::HashMap;
use std::collections::VecDeque;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use codex_app_server_protocol_types::ClientRequestSerializationScope;
use codex_app_server_transport::MAX_CONTROL_REQUEST_BYTES;
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use tokio::sync::Mutex;
use tracing::Instrument;

use crate::connection_rpc_gate::ConnectionRpcGate;
use crate::outgoing_message::ConnectionId;

pub const THREAD_PATH_ADMISSION_TIMED_OUT: &str = "thread path preparation admission timed out";
pub const THREAD_PATH_PREPARATION_TIMED_OUT: &str =
    "thread path preparation timed out; request not dispatched";

type BoxFutureUnit = Pin<Box<dyn Future<Output = ()> + Send + 'static>>;

const MAX_TOTAL_QUEUED_REQUESTS: usize = 1024;
const MAX_QUEUED_REQUESTS_PER_KEY: usize = 64;
// A valid turn can contain up to 1 MiB Unicode scalar values, which can occupy
// four bytes each in the serialized request. Keep queue admission above that
// protocol limit so turn validation, rather than overload handling, owns the
// boundary response.
const MAX_TOTAL_QUEUED_BYTES: usize = 32 * 1024 * 1024;
// Admit a 10 MiB fs/writeFile payload after base64 encoding and its JSON envelope.
const MAX_QUEUED_BYTES_PER_KEY: usize = 16 * 1024 * 1024;
const MAX_CONCURRENT_SHARED_READS: usize = 16;
const THREAD_PATH_PREPARATION_QUEUE: RequestSerializationQueueKey =
    RequestSerializationQueueKey::Global("thread-request-preparation");
/// Reserved slots per key for out-of-band control requests such as `turn/interrupt`.
///
/// Control requests carry no queued payload and never mutate ordered thread state, so
/// they are admitted from their own small budget instead of competing with queued
/// mutations. The cap still bounds control flooding.
const MAX_QUEUED_CONTROL_REQUESTS_PER_KEY: usize = 8;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum RequestSerializationQueueKey {
    Control(Box<RequestSerializationQueueKey>),
    /// Steering is ordered with other steering, never behind thread mutations.
    /// It retains ordinary payload accounting rather than the small control cap.
    Steering(Box<RequestSerializationQueueKey>),
    Global(&'static str),
    Thread {
        thread_id: String,
    },
    ThreadPath {
        path: PathBuf,
    },
    CommandExecProcess {
        connection_id: ConnectionId,
        process_id: String,
    },
    Process {
        connection_id: ConnectionId,
        process_handle: String,
    },
    FuzzyFileSearchSession {
        connection_id: ConnectionId,
        session_id: String,
    },
    FsWatch {
        connection_id: ConnectionId,
        watch_id: String,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestSerializationAccess {
    Exclusive,
    SharedRead,
    /// Reserved admission, but FIFO execution behind process registration.
    OrderedControl,
    /// Out-of-band control traffic for a key, such as `turn/interrupt`.
    ///
    /// Control requests run ahead of queued work on the same key because they observe or
    /// cancel in-flight state rather than mutating the ordered sequence. They cannot reorder
    /// two mutations relative to each other: mutations keep their own FIFO lane.
    Control,
}

impl RequestSerializationQueueKey {
    /// Production preparation is fallible and bounds the OS work even after a
    /// caller times out. The permit lives in the blocking closure, not its waiter.
    pub async fn try_from_scope(
        connection_id: ConnectionId,
        scope: ClientRequestSerializationScope,
    ) -> std::io::Result<(Self, RequestSerializationAccess)> {
        Ok(match scope {
            ClientRequestSerializationScope::Global(name) => {
                (Self::Global(name), RequestSerializationAccess::Exclusive)
            }
            ClientRequestSerializationScope::GlobalSharedRead(name) => {
                (Self::Global(name), RequestSerializationAccess::SharedRead)
            }
            ClientRequestSerializationScope::Thread { thread_id } => (
                Self::Thread {
                    thread_id: canonical_thread_key(thread_id),
                },
                RequestSerializationAccess::Exclusive,
            ),
            // Enqueue wraps this thread key in a separate control lane, allowing
            // cancellation while an ordered request is still running.
            ClientRequestSerializationScope::ThreadControl { thread_id } => (
                Self::Thread {
                    thread_id: canonical_thread_key(thread_id),
                },
                RequestSerializationAccess::Control,
            ),
            ClientRequestSerializationScope::ThreadPath { path } => {
                static RESOLVERS: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> =
                    std::sync::OnceLock::new();
                let admission = RESOLVERS
                    .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(4)))
                    .clone()
                    .acquire_owned();
                let permit = tokio::time::timeout(std::time::Duration::from_secs(1), admission)
                    .await
                    .map_err(|_| {
                        std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            THREAD_PATH_ADMISSION_TIMED_OUT,
                        )
                    })?
                    .map_err(|_| {
                        std::io::Error::new(
                            std::io::ErrorKind::WouldBlock,
                            "thread path preparation capacity exhausted",
                        )
                    })?;
                let resolution = tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    std::fs::canonicalize(path)
                });
                let path = tokio::time::timeout(std::time::Duration::from_secs(1), resolution)
                    .await
                    .map_err(|_| {
                        std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            THREAD_PATH_PREPARATION_TIMED_OUT,
                        )
                    })?
                    .map_err(std::io::Error::other)??;
                (
                    Self::ThreadPath { path },
                    RequestSerializationAccess::Exclusive,
                )
            }
            ClientRequestSerializationScope::CommandExecProcess { process_id } => (
                Self::CommandExecProcess {
                    connection_id,
                    process_id,
                },
                RequestSerializationAccess::Exclusive,
            ),
            ClientRequestSerializationScope::Process { process_handle } => (
                Self::Process {
                    connection_id,
                    process_handle,
                },
                RequestSerializationAccess::Exclusive,
            ),
            ClientRequestSerializationScope::FuzzyFileSearchSession { session_id } => (
                Self::FuzzyFileSearchSession {
                    connection_id,
                    session_id,
                },
                RequestSerializationAccess::Exclusive,
            ),
            ClientRequestSerializationScope::FsWatch { watch_id } => (
                Self::FsWatch {
                    connection_id,
                    watch_id,
                },
                RequestSerializationAccess::Exclusive,
            ),
        })
    }
}

fn canonical_thread_key(thread_id: String) -> String {
    codex_protocol::ThreadId::from_string(&thread_id)
        .map(|id| id.to_string())
        .unwrap_or(thread_id)
}

/// Request-scoped key evidence, published by the bounded resolver. Dropping
/// or resolving a ticket never grants mutation authority to another URL.
#[derive(Clone, Default)]
pub struct ThreadPreparationIdentity {
    state: Arc<std::sync::OnceLock<Option<RequestSerializationQueueKey>>>,
}

impl ThreadPreparationIdentity {
    pub fn settle(&self, thread_id: Option<String>) {
        let _ = self.state.set(thread_id.map(|thread_id| RequestSerializationQueueKey::Thread {
            thread_id: canonical_thread_key(thread_id),
        }));
    }

    fn known_key(key: RequestSerializationQueueKey) -> Self {
        let this = Self::default();
        let _ = this.state.set(Some(key));
        this
    }

    fn may_alias(&self, key: &RequestSerializationQueueKey) -> bool {
        match self.state.get() {
            None => true,
            Some(Some(predecessor)) => predecessor == key,
            Some(None) => false,
        }
    }
}

pub struct QueuedInitializedRequest {
    gate: Arc<ConnectionRpcGate>,
    estimated_bytes: usize,
    retain_settlement: bool,
    preparation_identity: Option<ThreadPreparationIdentity>,
    future: BoxFutureUnit,
}

impl QueuedInitializedRequest {

    pub fn new_with_estimated_bytes(
        gate: Arc<ConnectionRpcGate>,
        estimated_bytes: usize,
        future: impl Future<Output = ()> + Send + 'static,
    ) -> Self {
        Self {
            gate,
            estimated_bytes,
            retain_settlement: false,
            preparation_identity: None,
            future: Box::pin(future),
        }
    }

    pub fn retain_settlement(mut self, retain: bool) -> Self {
        self.retain_settlement = retain;
        self
    }

    pub fn with_preparation_identity(mut self, identity: ThreadPreparationIdentity) -> Self {
        self.preparation_identity = Some(identity);
        self
    }

    pub async fn run(self) {
        let Self { gate, future, retain_settlement, .. } = self;
        if let Err(error) = gate.run(future, retain_settlement).await {
            tracing::error!(?error, "initialized request handler task failed");
        }
    }

    fn belongs_to_gate(&self, gate: &Arc<ConnectionRpcGate>) -> bool {
        Arc::ptr_eq(&self.gate, gate)
    }
}

struct QueuedSerializedRequest {
    access: RequestSerializationAccess,
    request: QueuedInitializedRequest,
}

impl QueuedSerializedRequest {
    fn estimated_bytes(&self) -> usize {
        self.request.estimated_bytes
    }

    fn is_control(&self) -> bool {
        matches!(
            self.access,
            RequestSerializationAccess::Control | RequestSerializationAccess::OrderedControl
        )
    }
}

#[derive(Clone, Copy, Default)]
struct QueuedLoad {
    ordinary: usize,
    bytes: usize,
    control: usize,
}

impl QueuedLoad {
    fn add(&mut self, request: &QueuedSerializedRequest) {
        if request.is_control() {
            self.control += 1;
        } else {
            self.ordinary += 1;
            self.bytes += request.estimated_bytes();
        }
    }

    fn subtract(&mut self, removed: Self) {
        self.ordinary -= removed.ordinary;
        self.bytes -= removed.bytes;
        self.control -= removed.control;
    }
}

/// Per-key queues split into an ordered mutation lane and a control lane.
///
/// The ordered lane preserves strict FIFO between state mutations. The control lane is
/// drained first so an interrupt is never stuck behind unrelated queued work.
#[derive(Default)]
struct KeyQueues {
    control: VecDeque<QueuedSerializedRequest>,
    ordered: VecDeque<QueuedSerializedRequest>,
    load: QueuedLoad,
    changed: Arc<tokio::sync::Notify>,
    // None = idle, Some(None) = active ticket with no identity evidence.
    active_preparation: Option<Option<ThreadPreparationIdentity>>,
}

impl KeyQueues {
    fn preparation_may_alias(&self, key: &RequestSerializationQueueKey) -> bool {
        self.active_preparation.iter().chain(self.ordered.iter().map(|queued| {
            &queued.request.preparation_identity
        })).any(|identity| identity.as_ref().is_none_or(|ticket| ticket.may_alias(key)))
    }

    fn push(&mut self, request: QueuedSerializedRequest) {
        self.load.add(&request);
        if request.access == RequestSerializationAccess::Control {
            self.control.push_back(request);
        } else {
            self.ordered.push_back(request);
        }
        self.changed.notify_one();
    }

    fn pop(&mut self) -> Option<QueuedSerializedRequest> {
        let request = self.control.pop_front().or_else(|| self.ordered.pop_front())?;
        let mut removed = QueuedLoad::default();
        removed.add(&request);
        self.load.subtract(removed);
        Some(request)
    }

    fn cancel_for_gate(&mut self, gate: &Arc<ConnectionRpcGate>) -> QueuedLoad {
        let mut removed = QueuedLoad::default();
        let mut retain = |request: &QueuedSerializedRequest| {
            if request.request.belongs_to_gate(gate) {
                removed.add(request);
                false
            } else {
                true
            }
        };
        self.control.retain(&mut retain);
        self.ordered.retain(retain);
        self.load.subtract(removed);
        if removed.ordinary != 0 || removed.control != 0 {
            // Removing a writer can admit readers while another read is running.
            self.changed.notify_one();
        }
        removed
    }
}

#[derive(Default)]
struct RequestSerializationState {
    queues: HashMap<RequestSerializationQueueKey, KeyQueues>,
    total_queued: usize,
    total_queued_bytes: usize,
    total_control: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestAdmissionError {
    TotalQueue,
    PerKeyQueue,
    TotalBytes,
    PerKeyBytes,
    /// The per-key control lane is saturated. Bounds interrupt flooding without letting
    /// queued mutations starve control traffic.
    ControlLane,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestAdmission {
    Accepted,
    Rejected(RequestAdmissionError),
}

#[derive(Clone, Default)]
pub struct RequestSerializationQueues {
    inner: Arc<Mutex<RequestSerializationState>>,
}

impl RequestSerializationQueues {


    pub async fn enqueue(
        &self,
        key: RequestSerializationQueueKey,
        access: RequestSerializationAccess,
        request: QueuedInitializedRequest,
    ) -> RequestAdmission {
        self.enqueue_inner(
            key,
            access,
            request,
            None::<fn(QueuedInitializedRequest) -> QueuedInitializedRequest>,
        )
        .await
    }

    pub async fn enqueue_thread_path_preparation(
        &self,
        request: QueuedInitializedRequest,
    ) -> RequestAdmission {
        self.enqueue(
            THREAD_PATH_PREPARATION_QUEUE,
            RequestSerializationAccess::Exclusive,
            request,
        )
        .await
    }

    /// Publish directly only when every earlier preparation ticket is known
    /// not to alias this key. The check and insertion share the admission lock
    /// across connections; an unresolved ticket still fences all possible aliases.
    pub async fn enqueue_known_thread(
        &self,
        key: RequestSerializationQueueKey,
        request: QueuedInitializedRequest,
        defer: impl FnOnce(QueuedInitializedRequest) -> QueuedInitializedRequest,
    ) -> RequestAdmission {
        self.enqueue_inner(key, RequestSerializationAccess::Exclusive, request, Some(defer))
            .await
    }

    async fn enqueue_inner(
        &self,
        mut key: RequestSerializationQueueKey,
        access: RequestSerializationAccess,
        request: QueuedInitializedRequest,
        defer: Option<impl FnOnce(QueuedInitializedRequest) -> QueuedInitializedRequest>,
    ) -> RequestAdmission {
        let mut request = QueuedSerializedRequest { access, request };
        let is_control = request.is_control();
        // A separate drain is required: queue priority alone cannot interrupt a
        // handler that is already running and waiting for cancellation.
        if access == RequestSerializationAccess::Control {
            key = RequestSerializationQueueKey::Control(Box::new(key));
        }
        let should_spawn = {
            let mut state = self.inner.lock().await;
            if let Some(defer) = defer
                && state.queues.get(&THREAD_PATH_PREPARATION_QUEUE)
                    .is_some_and(|queue| queue.preparation_may_alias(&key))
            {
                let identity = ThreadPreparationIdentity::known_key(key);
                key = THREAD_PATH_PREPARATION_QUEUE;
                request.request = defer(request.request).with_preparation_identity(identity);
            }
            let existing = state.queues.get(&key);
            if is_control {
                // Match the independent outer control envelope. Never charge
                // ordinary bytes here: they may be full during an interrupt.
                if request.estimated_bytes() > MAX_CONTROL_REQUEST_BYTES {
                    return RequestAdmission::Rejected(RequestAdmissionError::TotalBytes);
                }
                if state.total_control >= MAX_TOTAL_QUEUED_REQUESTS {
                    return RequestAdmission::Rejected(RequestAdmissionError::ControlLane);
                }
                // Control traffic is admitted from its own reserved capacity and is excluded
                // from the queued-payload byte budget, so a thread saturated with large
                // queued mutations still accepts an interrupt.
                if existing.is_some_and(|queues| {
                    queues.load.control >= MAX_QUEUED_CONTROL_REQUESTS_PER_KEY
                }) {
                    return RequestAdmission::Rejected(RequestAdmissionError::ControlLane);
                }
            } else {
                if state.total_queued >= MAX_TOTAL_QUEUED_REQUESTS {
                    return RequestAdmission::Rejected(RequestAdmissionError::TotalQueue);
                }
                if existing
                    .is_some_and(|queues| queues.load.ordinary >= MAX_QUEUED_REQUESTS_PER_KEY)
                {
                    return RequestAdmission::Rejected(RequestAdmissionError::PerKeyQueue);
                }
                let request_bytes = request.estimated_bytes();
                if state.total_queued_bytes.saturating_add(request_bytes)
                    > MAX_TOTAL_QUEUED_BYTES
                {
                    return RequestAdmission::Rejected(RequestAdmissionError::TotalBytes);
                }
                let key_bytes = existing.map(|queues| queues.load.bytes).unwrap_or(0);
                if key_bytes.saturating_add(request_bytes) > MAX_QUEUED_BYTES_PER_KEY {
                    return RequestAdmission::Rejected(RequestAdmissionError::PerKeyBytes);
                }
            }
            // A preparation can finish after disconnect swept this gate. Treat
            // admitted work as immediately cancelled under the same queue lock,
            // without pinning its lease behind another connection's handler.
            if request.request.gate.cancellation_token().is_cancelled() {
                return RequestAdmission::Accepted;
            }
            let request_bytes = if is_control {
                0
            } else {
                request.estimated_bytes()
            };
            if is_control {
                state.total_control += 1;
            } else {
                state.total_queued += 1;
            }
            state.total_queued_bytes = state.total_queued_bytes.saturating_add(request_bytes);
            match state.queues.get_mut(&key) {
                Some(queues) => {
                    queues.push(request);
                    false
                }
                None => {
                    let mut queues = KeyQueues::default();
                    queues.push(request);
                    state.queues.insert(key.clone(), queues);
                    true
                }
            }
        };

        if should_spawn {
            let queues = self.clone();
            let span = tracing::debug_span!("app_server.serialized_request_queue", ?key);
            tokio::spawn(async move { queues.drain(key).await }.instrument(span));
        }
        RequestAdmission::Accepted
    }

    /// Drops work that has not yet left a serialization queue for a closing
    /// connection. Requests already handed to a drain are still rejected or
    /// cancelled by the connection gate itself.
    pub async fn cancel_for_gate(&self, gate: &Arc<ConnectionRpcGate>) -> usize {
        let mut state = self.inner.lock().await;
        let mut cancelled = 0;
        let mut cancelled_control = 0;
        let mut cancelled_bytes = 0usize;
        for queues in state.queues.values_mut() {
            let removed = queues.cancel_for_gate(gate);
            cancelled += removed.ordinary;
            cancelled_control += removed.control;
            cancelled_bytes += removed.bytes;
        }
        state.total_queued -= cancelled;
        state.total_control -= cancelled_control;
        state.total_queued_bytes = state.total_queued_bytes.saturating_sub(cancelled_bytes);
        cancelled + cancelled_control
    }

    async fn drain(self, key: RequestSerializationQueueKey) {
        let mut running = FuturesUnordered::new();
        let mut exclusive = false;
        let path_preparation = key == THREAD_PATH_PREPARATION_QUEUE;
        loop {
            let changed = {
                let mut state = self.inner.lock().await;
                let RequestSerializationState {
                    queues,
                    total_queued,
                    total_queued_bytes,
                    ..
                } = &mut *state;
                let Some(queue) = queues.get_mut(&key) else {
                    return;
                };
                if path_preparation && running.is_empty() {
                    queue.active_preparation = None;
                }
                loop {
                    let next = queue.control.front().or_else(|| queue.ordered.front());
                    let Some(next) = next else { break };
                    // Refill free reader slots, but never cross a queued writer.
                    if !running.is_empty()
                        && (exclusive
                            || next.access != RequestSerializationAccess::SharedRead
                            || running.len() >= MAX_CONCURRENT_SHARED_READS)
                    {
                        break;
                    }
                    let Some(request) = queue.pop() else { break };
                    if path_preparation {
                        queue.active_preparation = Some(request.request.preparation_identity.clone());
                    }
                    exclusive = request.access != RequestSerializationAccess::SharedRead;
                    let reserved = request.is_control();
                    if !reserved {
                        *total_queued -= 1;
                        *total_queued_bytes =
                            total_queued_bytes.saturating_sub(request.estimated_bytes());
                    }
                    running.push(async move {
                        request.request.run().await;
                        reserved
                    });
                }
                if running.is_empty() {
                    queues.remove(&key);
                    return;
                }
                Arc::clone(&queue.changed)
            };
            tokio::select! {
                biased;
                completed = running.next() => {
                    if running.is_empty() { exclusive = false; }
                    if completed == Some(true) {
                        self.inner.lock().await.total_control -= 1;
                    }
                }
                _ = changed.notified() => {}
            }
        }
    }
}


