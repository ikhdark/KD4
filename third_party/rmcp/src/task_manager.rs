//! Server-side runtime for the MCP Tasks extension (SEP-2663,
//! `io.modelcontextprotocol/tasks`).
//!
//! [`TaskManager`] owns the durable state for tasks a server has materialized
//! in response to task-eligible requests (currently `tools/call`). It:
//!
//! - spawns the underlying operation and tracks its lifecycle as a
//!   [`DetailedTask`] (`working` → terminal, optionally via `input_required`),
//! - answers `tasks/get` with the current state (including in-flight
//!   `inputRequests` and terminal `result`/`error` payloads),
//! - accepts `tasks/update` `inputResponses` and routes them to the running
//!   operation (ignoring unknown or already-answered keys per spec),
//! - handles cooperative `tasks/cancel`,
//! - enforces TTL-based expiry (`ttl_ms`), marking overdue tasks `failed`.
//!
//! Tasks are only durably observable once [`TaskManager::spawn`] returns,
//! satisfying the spec requirement that a server not return `CreateTaskResult`
//! before `tasks/get` for that id would resolve.

use std::{
    collections::{BTreeSet, HashMap},
    panic::{AssertUnwindSafe, catch_unwind},
    pin::Pin,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use futures::{Future, FutureExt};
use tokio::sync::oneshot;

use crate::{
    error::ErrorData as McpError,
    model::{
        CallToolResult, DetailedTask, InputRequest, InputRequests, JsonObject, Task, TaskPayload,
        TaskStatus,
    },
};

/// Default TTL (5 minutes, in milliseconds) applied when none is specified.
pub const DEFAULT_TASK_TTL_MS: u64 = 300_000;

/// Default suggested polling interval, in milliseconds.
pub const DEFAULT_POLL_INTERVAL_MS: u64 = 1_000;

/// Helper to generate an ISO 8601 timestamp for task metadata.
pub fn current_timestamp() -> String {
    crate::time::now_rfc3339()
}

/// Handle passed to a running task operation, allowing it to surface
/// server-to-client requests (elicitation, sampling, roots) mid-task and
/// await the client's `tasks/update` response.
#[derive(Clone)]
pub struct TaskContext {
    task_id: String,
    inner: Arc<Mutex<TaskManagerInner>>,
}

impl TaskContext {
    /// The id of the task this context belongs to.
    pub fn task_id(&self) -> &str {
        &self.task_id
    }

    /// Surface a server-to-client request under `key` and wait for the
    /// client's response delivered via `tasks/update`.
    ///
    /// While at least one request is outstanding the task reports
    /// `input_required` from `tasks/get`, with all outstanding requests in
    /// `inputRequests`. Keys must be unique over the lifetime of the task;
    /// reusing a key returns an error.
    pub async fn request_input(
        &self,
        key: impl Into<String>,
        request: InputRequest,
    ) -> Result<serde_json::Value, TaskExit> {
        let key = key.into();
        let (tx, rx) = oneshot::channel();
        {
            let mut inner = self.inner.lock().expect("task manager lock poisoned");
            let entry = inner.tasks.get_mut(&self.task_id).ok_or_else(|| {
                TaskExit::Error(McpError::internal_error(
                    "task no longer exists".to_string(),
                    None,
                ))
            })?;
            if entry.cancel_requested {
                return Err(TaskExit::Cancelled);
            }
            if entry.terminal.is_some() {
                return Err(TaskExit::Error(McpError::internal_error(
                    "task already finished",
                    None,
                )));
            }
            if !entry.used_input_keys.insert(key.clone()) {
                return Err(TaskExit::Error(McpError::internal_error(
                    format!("inputRequests key {key:?} was already used for this task"),
                    None,
                )));
            }
            entry.pending_inputs.insert(key.clone(), (request, tx));
            entry.touch();
        }
        let _registration = InputRegistration { context: self, key };
        // The sender is dropped when `tasks/cancel` clears pending inputs.
        rx.await.map_err(|_| TaskExit::Cancelled)
    }

    /// Update the human-readable status message of an active task.
    pub fn set_status_message(&self, message: impl Into<String>) {
        let message = message.into();
        let mut inner = self.inner.lock().expect("task manager lock poisoned");
        if let Some(entry) = inner.tasks.get_mut(&self.task_id)
            && entry.terminal.is_none()
            && entry.task.status_message.as_ref() != Some(&message)
        {
            entry.task.status_message = Some(message);
            entry.touch();
        }
    }

    /// Returns `true` if `tasks/cancel` has been received for this task.
    /// Cooperative: operations should check this and stop when set.
    pub fn is_cancel_requested(&self) -> bool {
        let inner = self.inner.lock().expect("task manager lock poisoned");
        inner
            .tasks
            .get(&self.task_id)
            .is_some_and(|e| e.cancel_requested)
    }

    /// Resolves once `tasks/cancel` has been received for this task (or
    /// immediately, if it already has). Cooperative: pair with
    /// `tokio::select!` around long-running work to implement a cancellation
    /// exit path.
    ///
    /// An operation that stops in response should return
    /// [`TaskExit::Cancelled`] so the task settles as `cancelled`. Returning
    /// [`TaskExit::Error`] settles as `failed`, and finishing the work
    /// anyway with an encodable result settles as `completed` — per
    /// SEP-2663 cancellation is cooperative and a task may reach a
    /// non-`cancelled` terminal status.
    pub async fn cancelled(&self) {
        let mut rx = {
            let inner = self.inner.lock().expect("task manager lock poisoned");
            let Some(entry) = inner.tasks.get(&self.task_id) else {
                return;
            };
            if entry.cancel_requested {
                return;
            }
            entry.cancel_signal.subscribe()
        };
        // Wait until the watch flips to true; a closed channel means the
        // manager dropped the entry, which also unblocks the operation.
        while !*rx.borrow_and_update() {
            if rx.changed().await.is_err() {
                return;
            }
        }
    }
}

// The key cannot be registered again, even after an answer or a dropped wait.
struct InputRegistration<'a> {
    context: &'a TaskContext,
    key: String,
}

impl Drop for InputRegistration<'_> {
    fn drop(&mut self) {
        let mut inner = self.context.inner.lock().expect("task manager lock poisoned");
        if let Some(entry) = inner.tasks.get_mut(&self.context.task_id)
            && entry.pending_inputs.remove(&self.key).is_some()
        {
            entry.touch();
            entry.task.status = entry.current_status();
        }
    }
}

/// How a task operation finished without producing a result.
#[expect(
    clippy::exhaustive_enums,
    reason = "error variant for task exit may only be due to error or cancellation"
)]
#[derive(Debug)]
pub enum TaskExit {
    /// The operation is exiting in response to a cancellation request;
    /// the task settles as terminal `cancelled`.
    Cancelled,
    /// A real failure; the task settles as terminal `failed` with the
    /// error inlined, even after `tasks/cancel` was received.
    Error(McpError),
}

impl From<McpError> for TaskExit {
    fn from(error: McpError) -> Self {
        TaskExit::Error(error)
    }
}

/// Boxed future representing the async operation backing a task.
pub type TaskFuture = Pin<Box<dyn Future<Output = Result<CallToolResult, TaskExit>> + Send>>;

struct TaskEntry {
    task: Task,
    /// Terminal payload, if the task has finished.
    terminal: Option<TaskPayload>,
    /// Running expiry or terminal eviction, depending on the payload.
    deadline: Option<Instant>,
    /// Outstanding input requests keyed by their unique identifier.
    pending_inputs: HashMap<String, (InputRequest, oneshot::Sender<serde_json::Value>)>,
    /// Every key ever used, to enforce uniqueness across the task lifetime.
    used_input_keys: std::collections::HashSet<String>,
    cancel_requested: bool,
    /// Signals the running operation that cancellation was requested
    /// (`true` once `tasks/cancel` arrives). Cooperative: the operation
    /// decides whether and how to stop.
    cancel_signal: tokio::sync::watch::Sender<bool>,
    join_handle: Option<tokio::task::JoinHandle<()>>,
}

impl TaskEntry {
    fn touch(&mut self) {
        self.task.last_updated_at = current_timestamp();
    }

    fn current_status(&self) -> TaskStatus {
        match &self.terminal {
            Some(payload) => payload.status(),
            None if !self.pending_inputs.is_empty() => TaskStatus::InputRequired,
            None => TaskStatus::Working,
        }
    }

    fn detailed(&self) -> DetailedTask {
        let payload = match &self.terminal {
            Some(p) => p.clone(),
            None if !self.pending_inputs.is_empty() => TaskPayload::InputRequired {
                input_requests: self
                    .pending_inputs
                    .iter()
                    .map(|(k, (req, _))| (k.clone(), req.clone()))
                    .collect::<InputRequests>(),
            },
            None => TaskPayload::Working,
        };
        DetailedTask::new(self.task.clone(), payload)
    }
}

#[derive(Default)]
struct TaskManagerInner {
    tasks: HashMap<String, TaskEntry>,
    deadlines: BTreeSet<(Instant, String)>,
    running: usize,
}

impl TaskManagerInner {
    fn settle(&mut self, id: &str, mut payload: TaskPayload, now: Instant) {
        let Some(entry) = self.tasks.get_mut(id) else {
            return;
        };
        if entry.terminal.is_some() {
            return;
        }
        if let Some(deadline) = entry.deadline {
            // Expiry wins even if no API call has swept this task yet.
            if deadline <= now {
                payload = expired_task();
            }
            self.deadlines.remove(&(deadline, id.to_owned()));
        }
        entry.deadline = task_deadline(now, entry.task.ttl_ms)
            .effective(id, "terminal_retention")
            .0;
        if let Some(deadline) = entry.deadline {
            self.deadlines.insert((deadline, id.to_owned()));
        }
        self.running -= 1;
        entry.terminal = Some(payload);
        entry.pending_inputs.clear();
        entry.touch();
        entry.task.status = entry.current_status();
        entry.join_handle = None;
    }

    // Expiry is opportunistic. Fail an overdue operation and start its
    // observation grace window; then evict when that second deadline is due.
    fn sweep_expired(&mut self, now: Instant) {
        while self.deadlines.first().is_some_and(|(deadline, _)| *deadline <= now) {
            let (_, id) = self.deadlines.pop_first().expect("deadline checked above");
            let entry = self.tasks.get_mut(&id).expect("indexed task must exist");
            entry.deadline = None;
            if entry.terminal.is_some() {
                self.tasks.remove(&id);
            } else {
                if let Some(handle) = entry.join_handle.take() {
                    handle.abort();
                }
                self.settle(&id, expired_task(), now);
            }
        }
    }
}

enum TaskDeadline {
    Unlimited,
    Finite {
        deadline: Instant,
        ttl_ms: u64,
    },
    Clamped {
        deadline: Instant,
        requested_ttl_ms: u64,
        effective_ttl_ms: u64,
    },
}

impl TaskDeadline {
    fn effective(self, task_id: &str, phase: &'static str) -> (Option<Instant>, Option<u64>) {
        match self {
            Self::Unlimited => (None, None),
            Self::Finite { deadline, ttl_ms } => (Some(deadline), Some(ttl_ms)),
            Self::Clamped {
                deadline,
                requested_ttl_ms,
                effective_ttl_ms,
            } => {
                tracing::warn!(
                    task_id,
                    phase,
                    requested_ttl_ms,
                    effective_ttl_ms,
                    operation = "Instant::checked_add",
                    disposition = "clamped_to_representable",
                    deadline_class = "finite",
                    "MCP task TTL exceeds the representable deadline"
                );
                (Some(deadline), Some(effective_ttl_ms))
            }
        }
    }
}

fn task_deadline(from: Instant, ttl_ms: Option<u64>) -> TaskDeadline {
    let Some(ttl_ms) = ttl_ms else {
        return TaskDeadline::Unlimited;
    };
    if let Some(deadline) = from.checked_add(Duration::from_millis(ttl_ms)) {
        return TaskDeadline::Finite { deadline, ttl_ms };
    }

    // Clamp to the greatest representable whole-millisecond delay. Keep the
    // successful lower bound and its Instant; the upper bound always overflows.
    let (mut low, mut high, mut deadline) = (0, ttl_ms, from);
    while high - low > 1 {
        let mid = low + (high - low) / 2;
        if let Some(candidate) = from.checked_add(Duration::from_millis(mid)) {
            low = mid;
            deadline = candidate;
        } else {
            high = mid;
        }
    }
    TaskDeadline::Clamped {
        deadline,
        requested_ttl_ms: ttl_ms,
        effective_ttl_ms: low,
    }
}

#[derive(Default)]
struct TaskManagerOwner {
    inner: Arc<Mutex<TaskManagerInner>>,
}

impl TaskManagerOwner {
    fn shutdown(&self) {
        let tasks = {
            let mut inner = self.inner.lock().expect("task manager lock poisoned");
            inner.deadlines.clear();
            inner.running = 0;
            std::mem::take(&mut inner.tasks)
        };
        for entry in tasks.into_values() {
            if let Some(handle) = entry.join_handle {
                handle.abort();
            }
        }
    }
}

impl Drop for TaskManagerOwner {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Options controlling a spawned task.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct TaskOptions {
    /// TTL in milliseconds; `None` means unlimited retention.
    pub ttl_ms: Option<u64>,
    /// Suggested polling interval in milliseconds.
    pub poll_interval_ms: Option<u64>,
    /// Initial status message.
    pub status_message: Option<String>,
}

impl Default for TaskOptions {
    fn default() -> Self {
        Self {
            ttl_ms: Some(DEFAULT_TASK_TTL_MS),
            poll_interval_ms: Some(DEFAULT_POLL_INTERVAL_MS),
            status_message: None,
        }
    }
}

impl TaskOptions {
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the TTL in milliseconds. `None` means unlimited retention.
    pub fn with_ttl_ms(mut self, ttl_ms: impl Into<Option<u64>>) -> Self {
        self.ttl_ms = ttl_ms.into();
        self
    }

    /// Set the suggested polling interval in milliseconds.
    pub fn with_poll_interval_ms(mut self, poll_interval_ms: u64) -> Self {
        self.poll_interval_ms = Some(poll_interval_ms);
        self
    }

    /// Set the initial status message.
    pub fn with_status_message(mut self, message: impl Into<String>) -> Self {
        self.status_message = Some(message.into());
        self
    }
}

/// Server-side task store and executor for the SEP-2663 Tasks extension.
///
/// Cheaply cloneable; all clones share the same state. Dropping the final
/// manager aborts running operations and clears state; task contexts alone
/// do not keep the manager alive.
///
/// # Retention
///
/// Entries are swept opportunistically on every `spawn` / `get_task` /
/// `update_task` / `cancel_task` / `running_task_count` call: non-terminal
/// tasks whose `ttl_ms` has elapsed are marked `failed` (their operation is
/// aborted), and terminal tasks are evicted after being retained for one
/// further `ttl_ms` window past their terminal transition so pollers can
/// observe the final state. The running deadline also applies when opening
/// the operation's start gate and settling its outcome, regardless of sweeps.
///
/// Note that the retention window intentionally extends past the
/// creation-based lifetime that `ttl_ms` advertises on the wire: a task that
/// runs to its TTL deadline is marked `failed` around `created + ttl_ms` and
/// stays observable until roughly `created + 2 × ttl_ms`. This is compliant —
/// SEP-2663 lets servers delete expired tasks *at any time* after the TTL,
/// so retaining them longer as an observation grace period is a server-side
/// policy choice, not a wire-contract change. Clients may treat the task as
/// unusable after `createdAt + ttlMs` regardless. A finite TTL that would
/// overflow the platform clock is clamped to the greatest representable delay.
/// Creation advertises that effective TTL; any further clamp for the terminal
/// observation window only affects internal retention.
///
/// Tasks with `ttl_ms: None` are retained for the lifetime of the manager
/// (spec: unlimited retention) — bound task creation or call
/// [`Self::shutdown`] yourself if you spawn such tasks in a long-lived
/// server. There is no background sweeper; an idle manager holds its entries
/// until the next call.
#[derive(Clone, Default)]
pub struct TaskManager {
    owner: Arc<TaskManagerOwner>,
}

impl TaskManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Spawn an operation as a task and return its seed [`Task`] state for a
    /// `CreateTaskResult`. The task is durably observable via
    /// [`Self::get_task`] before this method returns.
    ///
    /// `make_future` receives a [`TaskContext`] for mid-task input requests,
    /// status messages, and cooperative cancellation checks.
    pub fn spawn<F>(&self, options: TaskOptions, make_future: F) -> Task
    where
        F: FnOnce(TaskContext) -> TaskFuture,
    {
        let runtime = tokio::runtime::Handle::current();
        let task_id = uuid::Uuid::new_v4().to_string();
        let now = current_timestamp();
        let mut task = Task::new(task_id.clone(), TaskStatus::Working, now.clone(), now);
        let created = Instant::now();
        let (deadline, ttl_ms) =
            task_deadline(created, options.ttl_ms).effective(&task_id, "creation");
        task.ttl_ms = ttl_ms;
        task.poll_interval_ms = options.poll_interval_ms;
        task.status_message = options.status_message;

        let entry = TaskEntry {
            task: task.clone(),
            terminal: None,
            deadline,
            pending_inputs: HashMap::new(),
            used_input_keys: std::collections::HashSet::new(),
            cancel_requested: false,
            cancel_signal: tokio::sync::watch::channel(false).0,
            join_handle: None,
        };
        {
            let mut inner = self.owner.inner.lock().expect("task manager lock poisoned");
            inner.sweep_expired(Instant::now());
            if let Some(deadline) = entry.deadline {
                inner.deadlines.insert((deadline, task_id.clone()));
            }
            inner.running += 1;
            inner.tasks.insert(task_id.clone(), entry);
        }

        let context = TaskContext {
            task_id: task_id.clone(),
            inner: self.owner.inner.clone(),
        };
        let future = match catch_unwind(AssertUnwindSafe(|| make_future(context))) {
            Ok(future) => future,
            Err(_) => {
                self.owner.inner.lock().expect("task manager lock poisoned").settle(
                    &task_id,
                    failed_task("task operation panicked during construction"),
                    Instant::now(),
                );
                return task;
            }
        };
        let inner = self.owner.inner.clone();
        let id_for_task = task_id.clone();
        let originating_request = crate::service::ORIGINATING_REQUEST.try_with(Clone::clone).ok();
        let originating_version = crate::service::ORIGINATING_PROTOCOL_VERSION
            .try_with(Clone::clone)
            .ok();

        // Serialize expiry/shutdown with operation installation. Tokio does
        // not synchronously poll the spawned future; a concurrent finish
        // cannot acquire the mutex until its handle is recorded.
        // Register the handle before letting the operation start. Spawning
        // itself happens outside the lock: a stopped runtime may drop the
        // captured user future immediately.
        let (start, ready) = oneshot::channel();
        let handle = runtime.spawn(async move {
            if ready.await.is_err() {
                return;
            }
            {
                // The runtime can delay this task after the gate opens.
                // Do not start user work if it has already expired or been swept.
                let mut state = inner.lock().expect("task manager lock poisoned");
                let Some(entry) = state.tasks.get(&id_for_task) else {
                    return;
                };
                if entry.terminal.is_some() {
                    return;
                }
                let now = Instant::now();
                if entry.deadline.is_some_and(|deadline| deadline <= now) {
                    state.settle(&id_for_task, expired_task(), now);
                    return;
                }
            }
            let result = AssertUnwindSafe(run_task_operation(
                originating_request,
                originating_version,
                future,
            ))
            .catch_unwind()
            .await;
            let payload = match result {
                Ok(Ok(result)) => match payload_to_object(&result) {
                    Ok(result) => TaskPayload::Completed { result },
                    Err(failure) => failed_payload_conversion(
                        &id_for_task,
                        "CallToolResult",
                        failure,
                        serde_json::json!({
                            "contentBlocks": result.content.len(),
                            "structuredContent": value_shape(result.structured_content.as_ref()),
                            "hasMetadata": result.meta.is_some(),
                            "isError": result.is_error,
                        }),
                    ),
                },
                Ok(Err(TaskExit::Cancelled)) => TaskPayload::Cancelled,
                Ok(Err(TaskExit::Error(error))) => match payload_to_object(&error) {
                    Ok(error) => TaskPayload::Failed { error },
                    Err(failure) => failed_payload_conversion(
                        &id_for_task,
                        "ErrorData",
                        failure,
                        serde_json::json!({
                            "originalCode": error.code.0,
                            "originalMessage": bounded_detail(&error.message),
                            "originalData": value_shape(error.data.as_ref()),
                        }),
                    ),
                },
                Err(_) => failed_task("task operation panicked"),
            };
            inner.lock().expect("task manager lock poisoned").settle(
                &id_for_task,
                payload,
                Instant::now(),
            );
        });
        let mut state = self.owner.inner.lock().expect("task manager lock poisoned");
        let now = Instant::now();
        if let Some(entry) = state.tasks.get_mut(&task_id)
            && entry.terminal.is_none()
        {
            if entry.deadline.is_none_or(|deadline| now < deadline) {
                entry.join_handle = Some(handle);
                if start.send(()).is_err() {
                    state.settle(
                        &task_id,
                        failed_task("task runtime stopped before the operation could start"),
                        Instant::now(),
                    );
                }
                return task;
            }
            state.settle(&task_id, expired_task(), now);
        }
        // Closing the gate prevents polling user work; abort also releases
        // the captured future promptly.
        handle.abort();
        task
    }

    /// Handle `tasks/get`: return the current [`DetailedTask`] state.
    pub fn get_task(&self, task_id: &str) -> Result<DetailedTask, McpError> {
        let mut inner = self.owner.inner.lock().expect("task manager lock poisoned");
        inner.sweep_expired(Instant::now());
        let entry = inner
            .tasks
            .get_mut(task_id)
            .ok_or_else(|| unknown_task(task_id))?;
        entry.task.status = entry.current_status();
        Ok(entry.detailed())
    }

    /// Handle `tasks/update`: deliver `inputResponses` to the running
    /// operation. Unknown, already-answered, or superseded keys are ignored
    /// per spec; a partial set of responses is accepted.
    pub fn update_task(
        &self,
        task_id: &str,
        input_responses: impl IntoIterator<Item = (String, serde_json::Value)>,
    ) -> Result<(), McpError> {
        let mut inner = self.owner.inner.lock().expect("task manager lock poisoned");
        inner.sweep_expired(Instant::now());
        let entry = inner
            .tasks
            .get_mut(task_id)
            .ok_or_else(|| unknown_task(task_id))?;
        let mut changed = false;
        for (key, value) in input_responses {
            if let Some((_, tx)) = entry.pending_inputs.remove(&key) {
                changed = true;
                // Receiver dropped means the operation moved on; ignore.
                let _ = tx.send(value);
            }
        }
        if changed {
            entry.touch();
            entry.task.status = entry.current_status();
        }
        Ok(())
    }

    /// Handle `tasks/cancel`: cooperative cancellation (SEP-2663).
    ///
    /// Records the cancellation *intent* and acknowledges immediately, but
    /// does **not** abort the underlying future or force a terminal state.
    /// The operation observes cancellation via
    /// [`TaskContext::is_cancel_requested`] / [`TaskContext::cancelled`], or
    /// via the error returned from a pending [`TaskContext::request_input`]
    /// call (whose response channel is dropped here), and decides its own
    /// terminal status:
    ///
    /// - stops with [`TaskExit::Cancelled`] → recorded as `cancelled`,
    /// - stops with [`TaskExit::Error`] → recorded as `failed` with the
    ///   error inlined (a real failure after a cancel request is not masked),
    /// - finishes with an encodable result → recorded as `completed` — per
    ///   the spec, "the task may still reach a non-`cancelled` terminal status".
    pub fn cancel_task(&self, task_id: &str) -> Result<(), McpError> {
        let mut inner = self.owner.inner.lock().expect("task manager lock poisoned");
        inner.sweep_expired(Instant::now());
        let entry = inner
            .tasks
            .get_mut(task_id)
            .ok_or_else(|| unknown_task(task_id))?;
        if entry.cancel_requested {
            return Ok(());
        }
        entry.cancel_requested = true;
        let _ = entry.cancel_signal.send(true);
        if entry.terminal.is_none() {
            // Wake any operation parked on `request_input`: dropping the
            // response senders resolves those awaits with an error, giving
            // parked operations a cooperative exit path. The task leaves
            // `input_required` and reports `working` until it settles.
            entry.pending_inputs.clear();
            entry.touch();
            entry.task.status = entry.current_status();
        }
        Ok(())
    }

    /// Number of tasks currently in a non-terminal state.
    pub fn running_task_count(&self) -> usize {
        let mut inner = self.owner.inner.lock().expect("task manager lock poisoned");
        inner.sweep_expired(Instant::now());
        inner.running
    }

    /// Abort all running tasks and clear all task state.
    pub fn shutdown(&self) {
        self.owner.shutdown();
    }
}

fn expired_task() -> TaskPayload {
    failed_task("task expired: TTL elapsed before completion")
}

fn failed_task(message: &'static str) -> TaskPayload {
    internal_task_failure(message, None)
}

fn internal_task_failure(message: &'static str, data: Option<serde_json::Value>) -> TaskPayload {
    let error = McpError::internal_error(message, data);
    // Encode these known envelope fields directly, without retrying serialization.
    let mut object = JsonObject::new();
    object.insert("code".into(), error.code.0.into());
    object.insert("message".into(), error.message.into_owned().into());
    if let Some(data) = error.data {
        object.insert("data".into(), data);
    }
    TaskPayload::Failed { error: object }
}

fn unknown_task(task_id: &str) -> McpError {
    McpError::invalid_params(format!("unknown task: {task_id}"), None)
}

async fn run_task_operation(
    originating_request: Option<crate::model::RequestId>,
    originating_version: Option<Option<crate::model::ProtocolVersion>>,
    future: TaskFuture,
) -> Result<CallToolResult, TaskExit> {
    let operation = async move {
        match originating_version {
            Some(version) => crate::service::ORIGINATING_PROTOCOL_VERSION
                .scope(version, future)
                .await,
            None => future.await,
        }
    };
    match originating_request {
        Some(id) => crate::service::ORIGINATING_REQUEST.scope(id, operation).await,
        None => operation.await,
    }
}

enum PayloadConversionError {
    Serialize(serde_json::Error),
    NotAnObject,
}

fn payload_to_object(payload: &impl serde::Serialize) -> Result<JsonObject, PayloadConversionError> {
    match serde_json::to_value(payload).map_err(PayloadConversionError::Serialize)? {
        serde_json::Value::Object(map) => Ok(map),
        _ => Err(PayloadConversionError::NotAnObject),
    }
}

fn failed_payload_conversion(
    task_id: &str,
    payload_kind: &'static str,
    failure: PayloadConversionError,
    metadata: serde_json::Value,
) -> TaskPayload {
    let (kind, detail) = match failure {
        PayloadConversionError::Serialize(error) => {
            ("serialization_error", bounded_detail(&error.to_string()))
        }
        PayloadConversionError::NotAnObject => (
            "unexpected_shape",
            "MCP task payload did not serialize as an object".to_owned(),
        ),
    };
    tracing::warn!(
        task_id,
        payload_kind,
        failure_kind = kind,
        detail = %detail,
        payload_status = "failed",
        "MCP task payload conversion failed"
    );
    internal_task_failure(
        "MCP task payload conversion failed",
        Some(serde_json::json!({
            "taskId": task_id,
            "payloadKind": payload_kind,
            "failureKind": kind,
            "detail": detail,
            "terminalStatus": "failed",
            "payloadMetadata": metadata,
        })),
    )
}

fn bounded_detail(text: &str) -> String {
    const MAX_CHARS: usize = 256;
    match text.char_indices().nth(MAX_CHARS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

fn value_shape(value: Option<&serde_json::Value>) -> serde_json::Value {
    use serde_json::Value;
    match value {
        None => serde_json::json!({ "kind": "absent" }),
        Some(Value::Null) => serde_json::json!({ "kind": "null" }),
        Some(Value::Bool(_)) => serde_json::json!({ "kind": "boolean" }),
        Some(Value::Number(_)) => serde_json::json!({ "kind": "number" }),
        Some(Value::String(s)) => serde_json::json!({ "kind": "string", "bytes": s.len() }),
        Some(Value::Array(a)) => serde_json::json!({ "kind": "array", "items": a.len() }),
        Some(Value::Object(o)) => serde_json::json!({ "kind": "object", "fields": o.len() }),
    }
}
