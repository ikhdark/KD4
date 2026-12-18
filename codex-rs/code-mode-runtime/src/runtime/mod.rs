mod callbacks;
mod causal;
mod display_metrics;
mod globals;
mod module_loader;
mod observation_callbacks;
mod output_admission;
mod output_callbacks;
mod output_projection;
mod startup;
mod storage_callbacks;
mod timers;
mod tool_catalog;
mod value;

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::mpsc as std_mpsc;
use std::time::Instant;

use codex_code_mode_protocol::CodeModeToolKind;
use codex_code_mode_protocol::FunctionCallOutputContentItem;
use codex_protocol::ToolName;
use serde_json::Value as JsonValue;
use tokio::sync::mpsc;

use crate::TaskFailureHandler;
pub(crate) use output_admission::MAX_BUFFERED_OUTPUT_BYTES;
pub(crate) use output_admission::OutputAdmission;
pub(crate) use startup::prewarm_runtime;
pub(crate) use startup::spawn_runtime_with_catalog;
pub(crate) use tool_catalog::EnabledToolCatalog;

const TRACE_TARGET: &str = module_path!();
pub(crate) const MAX_ERROR_TEXT_BYTES: usize = 16 * 1024;
const ERROR_TRUNCATION_SUFFIX: &str = "\n[code mode error truncated]";

#[derive(Debug)]
pub(crate) enum RuntimeCommand {
    ToolResponse {
        id: String,
        result: JsonValue,
    },
    ToolError {
        id: String,
        error_text: String,
    },
    ToolResponseAfterDeadline {
        id: String,
        result: JsonValue,
        error_text: String,
    },
    NotificationResponse {
        id: String,
    },
    NotificationError {
        id: String,
        error_text: String,
    },
    TimersReady,
    Terminate,
}

#[derive(Debug)]
pub(crate) enum RuntimeEvent {
    Started,
    ContentItem {
        leading_item: Option<FunctionCallOutputContentItem>,
        item: FunctionCallOutputContentItem,
        admitted_bytes: usize,
    },
    YieldRequested,
    ToolCall {
        id: String,
        causal_predecessors: Option<Vec<String>>,
        name: ToolName,
        kind: CodeModeToolKind,
        input: Option<JsonValue>,
        timeout_ms: u64,
    },
    Notify {
        id: Option<String>,
        call_id: String,
        text: String,
    },
    NestedParentJoined {
        runtime_tool_call_id: String,
        suspended_at: Instant,
        resumed_at: Instant,
    },
    Result {
        stored_value_writes: HashMap<String, StoredValue>,
        error_text: Option<String>,
        output_loss: Option<codex_code_mode_protocol::OutputLoss>,
    },
    ThreadPanicked,
}

/// A session value and the serialized size of its entry, measured once when
/// stored so later cells and commits never reserialize it.
#[derive(Clone, Debug)]
pub(crate) struct StoredValue {
    /// Trusted display edit recipes captured from the tool-owned projector.
    /// Plain JSON values never infer or synthesize these registrations.
    pub(crate) presentation: Option<Arc<JsonValue>>,
    /// Immutable wire representation shared by loads and cell snapshots. A new
    /// allocation also identifies each write revision, including equal values.
    /// Each load parses a fresh JS value, so callers cannot mutate the store.
    pub(crate) serialized: Option<Arc<serde_json::value::RawValue>>,
    /// Transaction-only tombstone; never installed in the committed values map.
    pub(crate) deleted: bool,
    /// Serialized key, value and presentation bytes charged to the session limit.
    pub(crate) bytes: usize,
    /// Keys read by the producing cell. None means the bounded read set
    /// overflowed and the owner must compare the complete snapshot.
    pub(crate) read_dependencies: Option<Arc<HashSet<String>>>,
}

impl StoredValue {
    pub(crate) fn new(key: &str, value: JsonValue) -> Self {
        let serialized: Option<Arc<serde_json::value::RawValue>> =
            serde_json::value::to_raw_value(&value).ok().map(Arc::from);
        let bytes = serialized
            .as_ref()
            .and_then(|json| {
                stored_value_entry_bytes(key, &JsonValue::Null)
                    .checked_sub(4)
                    .and_then(|key_bytes| key_bytes.checked_add(json.get().len()))
            })
            .unwrap_or(usize::MAX);
        Self {
            bytes,
            presentation: None,
            serialized,
            deleted: false,
            read_dependencies: Some(Arc::new(HashSet::new())),
        }
    }

    pub(crate) fn deletion(key: &str) -> Self {
        let mut value = Self::new(key, JsonValue::Null);
        value.deleted = true;
        value
    }

    pub(crate) fn with_presentation(mut self, presentation: Option<JsonValue>) -> Self {
        if let Some(presentation) = presentation {
            let mut counter = JsonByteCounter::default();
            let bytes = serde_json::to_writer(&mut counter, &presentation)
                .map_or(usize::MAX, |()| counter.bytes);
            self.bytes = self.bytes.saturating_add(bytes);
            self.presentation = Some(Arc::new(presentation));
        }
        self
    }
}

struct RuntimeStart {
    config: RuntimeConfig,
    event_tx: mpsc::UnboundedSender<RuntimeEvent>,
    command_rx: std_mpsc::Receiver<RuntimeCommand>,
    isolate_handle_tx: tokio::sync::oneshot::Sender<Result<StartupIsolateHandle, String>>,
    runtime_command_tx: std_mpsc::Sender<RuntimeCommand>,
    admission_rx: tokio::sync::oneshot::Receiver<()>,
    task_failure_handler: Option<TaskFailureHandler>,
}

/// Dropping this gate before release abandons startup without evaluating user code.
pub(crate) struct RuntimeStartGate(tokio::sync::oneshot::Sender<()>);

impl RuntimeStartGate {
    pub(crate) fn release(self) -> Result<(), String> {
        self.0
            .send(())
            .map_err(|()| "code mode runtime ended before cell admission".to_string())
    }
}

// If startup times out or its caller is cancelled after the runtime sends a handle,
// dropping the unclaimed message still terminates the isolate.
struct StartupIsolateHandle(Option<RuntimeTerminationHandle>);

pub(crate) struct RuntimeTerminationHandle {
    isolate: v8::IsolateHandle,
    command_tx: std_mpsc::Sender<RuntimeCommand>,
}

impl RuntimeTerminationHandle {
    pub(crate) fn terminate_execution(&self) -> bool {
        let terminated = self.isolate.terminate_execution();
        let _ = self.command_tx.send(RuntimeCommand::Terminate);
        terminated
    }
}

impl StartupIsolateHandle {
    #[expect(
        clippy::expect_used,
        reason = "the private startup handle is consumed exactly once"
    )]
    fn into_inner(mut self) -> RuntimeTerminationHandle {
        self.0.take().expect("startup isolate handle")
    }
}

impl Drop for RuntimeTerminationHandle {
    fn drop(&mut self) {
        self.terminate_execution();
    }
}

// Historical bytes only. Scoped to one runtime session, never persisted,
// never a substitute for live file admission or a patch manifest.
pub(crate) type Preimages = Arc<Mutex<VecDeque<(String, String, Arc<str>)>>>;

struct RuntimeConfig {
    preimages: Preimages,
    tool_call_id: String,
    enabled_tools: Arc<EnabledToolCatalog>,
    source: String,
    stored_values: HashMap<String, StoredValue>,
    default_tool_timeout_ms: u64,
    output_admission: Arc<OutputAdmission>,
}

pub(super) struct RuntimeState {
    event_tx: mpsc::UnboundedSender<RuntimeEvent>,
    causal: causal::Capture,
    monotonic_origin: std::time::Instant,
    // The stored identity selects the local projection, not the wire callable.
    pending_tool_calls: HashMap<String, (v8::Global<v8::PromiseResolver>, ToolName)>,
    graph_observations: HashMap<String, codex_protocol::timing::observations::Span>,
    output_projector: v8::Global<v8::Function>,
    pending_notifications: HashMap<String, v8::Global<v8::PromiseResolver>>,
    pending_timeouts: HashMap<u64, timers::ScheduledTimeout>,
    unhandled_rejections: Vec<v8::Global<v8::Promise>>,
    untracked_rejections: usize,
    stored_values: HashMap<String, StoredValue>,
    preimages: Preimages,
    total_stored_value_bytes: usize,
    stored_value_writes: HashMap<String, StoredValue>,
    storage_limit_rejected: bool,
    edit_source: Option<String>,
    stored_value_reads: Option<HashSet<String>>,
    enabled_tools: Arc<EnabledToolCatalog>,
    next_tool_call_id: u64,
    tool_functions: HashMap<usize, v8::Global<v8::Function>>,
    next_notification_id: u64,
    next_timeout_id: u64,
    default_tool_timeout_ms: u64,
    tool_call_id: String,
    timer_scheduler: timers::TimerScheduler,
    exit_requested: bool,
    output_admission: Arc<OutputAdmission>,
}

pub(crate) const MAX_OUTSTANDING_CALLBACKS_PER_CELL: usize = 128;
pub(crate) const MAX_SESSION_STORED_VALUES: usize = 256;
pub(crate) const MAX_SESSION_STORED_VALUE_BYTES: usize = 8 * 1024 * 1024;
/// Keys returned by one `listKeys` page when the caller does not ask.
pub(crate) const DEFAULT_LIST_KEYS_LIMIT: u64 = 32;
/// Largest `listKeys` page. A larger request is clamped to this and paged with
/// `next_after`, so the ceiling bounds one result without hiding any key.
/// Public so the tool contract can state the real number to the model.
pub const MAX_LIST_KEYS_LIMIT: u64 = 64;

/// Counts serialized bytes without retaining them.
#[derive(Default)]
pub(crate) struct JsonByteCounter {
    pub(crate) bytes: usize,
}

impl std::io::Write for JsonByteCounter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.bytes = self.bytes.saturating_add(buffer.len());
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn stored_value_entry_bytes(key: &str, value: &JsonValue) -> usize {
    let mut counter = JsonByteCounter::default();
    if serde_json::to_writer(&mut counter, key).is_err()
        || serde_json::to_writer(&mut counter, value).is_err()
    {
        return usize::MAX;
    }
    counter.bytes
}

pub(crate) fn stored_values_with_writes_within_limits(
    current: &HashMap<String, StoredValue>,
    writes: &HashMap<String, StoredValue>,
) -> bool {
    let entry_count = current
        .keys()
        .filter(|key| !writes.contains_key(*key))
        .count()
        + writes.values().filter(|value| !value.deleted).count();
    if entry_count > MAX_SESSION_STORED_VALUES {
        return false;
    }

    current
        .iter()
        .filter(|(key, _)| !writes.contains_key(*key))
        .chain(writes.iter().filter(|(_, value)| !value.deleted))
        .try_fold(0usize, |total, (_, stored)| total.checked_add(stored.bytes))
        .is_some_and(|bytes| bytes <= MAX_SESSION_STORED_VALUE_BYTES)
}

pub(crate) fn apply_stored_value_writes(
    current: &mut HashMap<String, StoredValue>,
    writes: HashMap<String, StoredValue>,
) {
    for (key, mut value) in writes {
        if value.deleted {
            current.remove(&key);
        } else {
            value.read_dependencies = None;
            current.insert(key, value);
        }
    }
}

pub(crate) fn stored_value_limit_message() -> String {
    format!(
        "code mode session storage exceeds its limit of {MAX_SESSION_STORED_VALUES} entries or {MAX_SESSION_STORED_VALUE_BYTES} serialized bytes. Inspect listKeys().usage and paged entry_bytes for charged bytes without loading values; retire only obsolete keys with deleteStored. Preserve completed results; do not rerun their producers."
    )
}

impl RuntimeState {
    pub(super) fn outstanding_callbacks(&self) -> usize {
        self.pending_tool_calls.len() + self.pending_notifications.len()
    }

    pub(super) fn can_admit_callback(&self) -> bool {
        self.outstanding_callbacks() < MAX_OUTSTANDING_CALLBACKS_PER_CELL
    }

    pub(super) fn stored_value_completion(&mut self) -> HashMap<String, StoredValue> {
        std::mem::take(&mut self.stored_value_writes)
    }
}

pub(super) enum CompletionState {
    Pending,
    Completed {
        stored_value_writes: HashMap<String, StoredValue>,
        error_text: Option<String>,
    },
}

fn run_runtime<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    projector: v8::Global<v8::Function>,
    helpers: globals::PreparedHelpers<'s>,
    start: RuntimeStart,
) {
    let RuntimeStart {
        config,
        event_tx,
        command_rx,
        isolate_handle_tx,
        runtime_command_tx,
        admission_rx,
        ..
    } = start;
    if isolate_handle_tx.is_closed() {
        return;
    }
    let isolate_handle = scope.thread_safe_handle();
    if isolate_handle_tx
        .send(Ok(StartupIsolateHandle(Some(RuntimeTerminationHandle {
            isolate: isolate_handle,
            command_tx: runtime_command_tx.clone(),
        }))))
        .is_err()
    {
        return;
    }
    // Initialization must report its result before the session can admit the
    // cell. The native thread cannot evaluate user code until that admission.
    if admission_rx.blocking_recv().is_err() {
        return;
    }
    let timer_scheduler = timers::TimerScheduler::new(runtime_command_tx);
    let total_stored_value_bytes = config
        .stored_values
        .values()
        .fold(0usize, |total, stored| total.saturating_add(stored.bytes));
    scope.set_slot(RuntimeState {
        event_tx: event_tx.clone(),
        causal: causal::Capture::default(),
        monotonic_origin: std::time::Instant::now(),
        pending_tool_calls: HashMap::new(),
        graph_observations: HashMap::new(),
        output_projector: projector,
        pending_notifications: HashMap::new(),
        pending_timeouts: HashMap::new(),
        unhandled_rejections: Vec::new(),
        untracked_rejections: 0,
        stored_values: config.stored_values,
        preimages: config.preimages,
        total_stored_value_bytes,
        stored_value_writes: HashMap::new(),
        storage_limit_rejected: false,
        edit_source: None,
        stored_value_reads: Some(HashSet::new()),
        enabled_tools: config.enabled_tools,
        next_tool_call_id: 1,
        tool_functions: HashMap::new(),
        next_notification_id: 1,
        next_timeout_id: 1,
        default_tool_timeout_ms: config.default_tool_timeout_ms,
        tool_call_id: config.tool_call_id,
        timer_scheduler,
        exit_requested: false,
        output_admission: config.output_admission,
    });

    causal::install(scope);
    if let Err(error_text) = globals::install_globals(scope, helpers) {
        send_result(scope, &event_tx, HashMap::new(), Some(error_text));
        return;
    }

    let _ = event_tx.send(RuntimeEvent::Started);

    let evaluation = {
        v8::scope!(let scope, scope);
        module_loader::evaluate_main_module(scope, &config.source)
    };
    // A local anchor check can throw before apply_patch_plan ever sees the
    // replacements. Keep only the submitted text, never the module or closures.
    if config.source.len() <= 128 * 1024
        && let Some(state) = scope.get_slot_mut::<RuntimeState>()
    {
        state.edit_source = Some(config.source);
    }
    let pending_promise = match evaluation {
        Ok(pending_promise) => pending_promise,
        Err(error_text) => {
            capture_scope_send_error(scope, &event_tx, Some(error_text));
            return;
        }
    };

    match module_loader::completion_state(scope, pending_promise.as_ref()) {
        CompletionState::Completed {
            stored_value_writes,
            error_text,
        } => {
            send_result(scope, &event_tx, stored_value_writes, error_text);
            return;
        }
        CompletionState::Pending => {}
    }

    let mut pending_promise = pending_promise;
    loop {
        v8::scope!(let scope, scope);
        let root = pending_promise
            .as_ref()
            .map(|promise| v8::Local::new(scope, promise));
        let suspended_at = root
            .as_ref()
            .is_some_and(|promise| promise.state() == v8::PromiseState::Pending)
            .then(Instant::now);
        let Ok(command) = command_rx.recv() else {
            break;
        };
        let wait = suspended_at.map(|suspended_at| (suspended_at, Instant::now()));
        let mut settled_tool_call = None;
        if let RuntimeCommand::ToolResponse { id, .. }
        | RuntimeCommand::ToolError { id, .. }
        | RuntimeCommand::ToolResponseAfterDeadline { id, .. } = &command
            && let Some(state) = scope.get_slot_mut::<RuntimeState>()
        {
            state.causal.waking(Some(id));
        }
        match command {
            RuntimeCommand::Terminate => break,
            RuntimeCommand::ToolResponse { id, result } => {
                tracing::info!(event.name = "codex.code_mode_nested_tool.runtime_receive",
                    runtime_tool_call_id = %id, transport_outcome = "completed",
                    endpoint = "runtime_command_received", "runtime received nested result");
                match module_loader::resolve_tool_response(scope, &id, Ok(result), None) {
                    Ok(settlement) => settled_tool_call = settlement.map(|outcome| (id, outcome)),
                    Err(error_text) => {
                        capture_scope_send_error(scope, &event_tx, Some(error_text));
                        return;
                    }
                }
            }
            // ToolError can also carry a synthetic wrapper timeout or cancellation.
            RuntimeCommand::ToolError { id, error_text } => {
                tracing::info!(event.name = "codex.code_mode_nested_tool.runtime_receive",
                    runtime_tool_call_id = %id, transport_outcome = "failed",
                    endpoint = "runtime_command_received", "runtime received nested error");
                match module_loader::resolve_tool_response(scope, &id, Err(error_text), None) {
                    Ok(settlement) => settled_tool_call = settlement.map(|outcome| (id, outcome)),
                    Err(runtime_error) => {
                        capture_scope_send_error(scope, &event_tx, Some(runtime_error));
                        return;
                    }
                }
            }
            RuntimeCommand::NotificationResponse { id } => {
                if let Err(runtime_error) =
                    module_loader::resolve_notification_response(scope, &id, Ok(()))
                {
                    capture_scope_send_error(scope, &event_tx, Some(runtime_error));
                    return;
                }
            }
            RuntimeCommand::ToolResponseAfterDeadline { id, result, error_text } => {
                match module_loader::resolve_tool_response(scope, &id, Err(error_text), Some(result)) {
                    Ok(settlement) => settled_tool_call = settlement.map(|outcome| (id, outcome)),
                    Err(runtime_error) => {
                        capture_scope_send_error(scope, &event_tx, Some(runtime_error));
                        return;
                    }
                }
            }
            RuntimeCommand::NotificationError { id, error_text } => {
                if let Err(runtime_error) =
                    module_loader::resolve_notification_response(scope, &id, Err(error_text))
                {
                    capture_scope_send_error(scope, &event_tx, Some(runtime_error));
                    return;
                }
            }
            RuntimeCommand::TimersReady => {
                let fired = scope
                    .get_slot::<RuntimeState>()
                    .map(|state| state.timer_scheduler.take_fired())
                    .unwrap_or_default();
                for id in fired {
                    match timers::invoke_timeout_callback(scope, id) {
                        Ok(ControlFlow::Continue(())) => {}
                        Ok(ControlFlow::Break(())) => {
                            capture_scope_send_error(scope, &event_tx, None);
                            return;
                        }
                        Err(runtime_error) => {
                            capture_scope_send_error(scope, &event_tx, Some(runtime_error));
                            return;
                        }
                    }
                    scope.perform_microtask_checkpoint();
                    if let CompletionState::Completed {
                        stored_value_writes,
                        error_text,
                    } = module_loader::completion_state(scope, pending_promise.as_ref())
                    {
                        send_result(scope, &event_tx, stored_value_writes, error_text);
                        return;
                    }
                }
            }
        }

        scope.perform_microtask_checkpoint();
        if let Some(state) = scope.get_slot_mut::<RuntimeState>() {
            state.causal.waking(None);
        }
        // Every result delivered while the module promise was pending woke
        // the suspended module, whether or not it also settled that promise.
        if let (Some((runtime_tool_call_id, outcome)), Some((suspended_at, resumed_at))) =
            (settled_tool_call, wait)
            && !module_loader::exit_requested(scope)
            && !scope.is_execution_terminating()
        {
            tracing::debug!(
                event.name = "codex.code_mode_nested_tool.runtime_parent_join",
                runtime_tool_call_id = %runtime_tool_call_id,
                outcome = ?outcome,
                "nested tool settlement woke the pending module"
            );
            let _ = event_tx.send(RuntimeEvent::NestedParentJoined {
                runtime_tool_call_id,
                suspended_at,
                resumed_at,
            });
        }
        match module_loader::completion_state(scope, pending_promise.as_ref()) {
            CompletionState::Completed {
                stored_value_writes,
                error_text,
            } => {
                send_result(scope, &event_tx, stored_value_writes, error_text);
                return;
            }
            CompletionState::Pending => {}
        }

        if let Some(promise) = pending_promise.as_ref() {
            let promise = v8::Local::new(scope, promise);
            if promise.state() != v8::PromiseState::Pending {
                pending_promise = None;
            }
        }
    }
}

fn capture_scope_send_error(
    scope: &mut v8::PinScope<'_, '_>,
    event_tx: &mpsc::UnboundedSender<RuntimeEvent>,
    error_text: Option<String>,
) {
    let stored_value_writes = scope
        .get_slot_mut::<RuntimeState>()
        .map(RuntimeState::stored_value_completion)
        .unwrap_or_default();

    send_result(scope, event_tx, stored_value_writes, error_text);
}

fn unawaited_tool_error(scope: &v8::PinScope<'_, '_>) -> Option<String> {
    scope.get_slot::<RuntimeState>().and_then(|state| {
        (!state.pending_tool_calls.is_empty()).then(|| {
            format!(
                "cell completed with {} unawaited tool call(s); outstanding tool work is cancelled",
                state.pending_tool_calls.len()
            )
        })
    })
}

// Drop the oversized backing buffer before notification drain.
fn clip_runtime_error(text: &str) -> String {
    let mut end = MAX_ERROR_TEXT_BYTES - ERROR_TRUNCATION_SUFFIX.len();
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut bounded = String::with_capacity(MAX_ERROR_TEXT_BYTES);
    bounded.push_str(&text[..end]);
    bounded.push_str(ERROR_TRUNCATION_SUFFIX);
    bounded
}

fn send_result(
    scope: &v8::PinScope<'_, '_>,
    event_tx: &mpsc::UnboundedSender<RuntimeEvent>,
    mut stored_value_writes: HashMap<String, StoredValue>,
    error_text: Option<String>,
) {
    // Timer exit bypasses completion_state. Every terminal path must reject
    // abandoned tools, including exit(), without replacing an earlier error.
    // Exception rendering may itself call exit(); do not turn that exit into
    // a formatting failure. Outstanding tools still retain their error below.
    let error_text = error_text.filter(|_| {
        !scope.get_slot::<RuntimeState>().is_some_and(|state| state.exit_requested)
    });
    let error_text = error_text.or_else(|| unawaited_tool_error(scope));
    // Catching an admission error and completing successfully can compact and
    // commit retained evidence. A failed quota-exceeding cell is transactional:
    // do not commit the prefix of its writes.
    if error_text.is_some()
        && scope
            .get_slot::<RuntimeState>()
            .is_some_and(|state| state.storage_limit_rejected)
    {
        stored_value_writes.clear();
    }
    // Preserve the normal store transaction, including concurrent read checks,
    // cancellation and quota rejection. Never replay code or replace a user key.
    let mut error_text = error_text;
    if let Some(error) = error_text.as_mut()
        && !error.contains("\nHelper ")
        && let Some(state) = scope.get_slot::<RuntimeState>()
        && state.next_tool_call_id == 1
        && state.next_notification_id == 1
        && !state.storage_limit_rejected
        && let Some(source) = &state.edit_source
        // A previously stored builder can fail inside its own anchor check.
        // The caller's source need not name a patch or storage operation.
        && (state.stored_value_reads.as_ref().is_none_or(|reads| !reads.is_empty())
            || ["apply_patch", "replace", "store("].iter().any(|marker| source.contains(*marker)))
        && state.stored_values.keys().filter(|key| key.starts_with("edit_source:")).count() < 4
    {
        let key = format!("edit_source:{}", uuid::Uuid::new_v4());
        if !state.stored_values.contains_key(&key) && !stored_value_writes.contains_key(&key) {
            let draft = StoredValue::new(&key, JsonValue::String(source.clone()));
            if state.stored_values.len() < MAX_SESSION_STORED_VALUES
                && state.total_stored_value_bytes.saturating_add(draft.bytes) <= MAX_SESSION_STORED_VALUE_BYTES
            {
                stored_value_writes.insert(key.clone(), draft);
                error.push_str(&format!(
                    "\nDraft source: load({key:?}) after store commit. Reuse only needed text; revalidate anchors and guards, do not replay the cell. Retire with deleteStored."
                ));
            }
        }
    }
    if !stored_value_writes.is_empty() {
        let reads = scope
            .get_slot::<RuntimeState>()
            .and_then(|state| state.stored_value_reads.clone())
            .map(Arc::new);
        for stored in stored_value_writes.values_mut() {
            stored.read_dependencies = reads.clone();
        }
    }
    let error_text = error_text.map(|text| {
        if let Some((diagnostic, graph)) = text.split_once("\nHelper results:\n")
            && let Some(state) = scope.get_slot::<RuntimeState>()
        {
            let evidence_prefix = format!("Code mode helper evidence {}\n", uuid::Uuid::new_v4());
            let evidence_text = format!("{evidence_prefix}{text}");
            let evidence_bytes = evidence_text.len();
            // The full item uses the normal bounded output owner. The core
            // hides it only after matching this host envelope and exact size;
            // admission loss remains explicit and never authorizes replay.
            state.emit_output(FunctionCallOutputContentItem::InputText { text: evidence_text });
            let nodes = graph
                .starts_with("{\n")
                .then(|| value::decode_helper_graph(graph))
                .flatten();
            let nodes = nodes.as_ref().and_then(JsonValue::as_object);
            let first_node_line = diagnostic.bytes().filter(|byte| *byte == b'\n').count() + 5;
            let mut summaries = Vec::new();
            let mut summary_bytes = 2;
            for (index, (id, node)) in nodes.into_iter().flat_map(|nodes| nodes.iter()).enumerate() {
                let summary = serde_json::json!({
                    "node_id": id,
                    "status": node.get("status").and_then(JsonValue::as_str)
                        .filter(|status| matches!(*status, "fulfilled" | "rejected" | "skipped")),
                    "input_index": node.get("input_index").and_then(JsonValue::as_u64),
                    "evidence_line": first_node_line + index,
                    "evidence_complete": node.get("_codex_evidence").is_none_or(|metadata| metadata["complete"] != false),
                });
                summary_bytes += summary.to_string().len() + 1;
                if summaries.len() >= 16 || summary_bytes > 4096 { break; }
                summaries.push(summary);
            }
            let mut end = diagnostic.len().min(1024);
            while !diagnostic.is_char_boundary(end) { end -= 1; }
            let omitted_node_summaries = nodes.map_or(0, |nodes| nodes.len().saturating_sub(summaries.len()));
            return serde_json::json!({
                "kind": "code_mode_helper_failure", "version": 1,
                "diagnostic": &diagnostic[..end],
                "evidence_prefix": evidence_prefix, "evidence_bytes": evidence_bytes,
                "node_count": nodes.map(serde_json::Map::len),
                "omitted_node_summaries": omitted_node_summaries,
                "nodes": summaries,
                "evidence_complete": nodes.is_some_and(|nodes| nodes.values().all(|node|
                    node.get("_codex_evidence").is_none_or(|metadata| metadata["complete"] != false))),
                "retry_safe": false,
            }).to_string();
        }
        if let Some((diagnostic, _)) = text.split_once("\nHelper evidence:\n")
            && text.len() > 1024
            && let Some(state) = scope.get_slot::<RuntimeState>()
        {
            let prefix = format!("Code mode helper evidence {}\n", uuid::Uuid::new_v4());
            let bytes = prefix.len() + text.len();
            if state.try_emit_output(FunctionCallOutputContentItem::InputText {
                text: format!("{prefix}{text}"),
            }) {
                let mut end = diagnostic.len().min(640);
                while !diagnostic.is_char_boundary(end) { end -= 1; }
                return serde_json::json!({
                    "kind":"code_mode_helper_failure", "version":1, "attachment":"evidence",
                    "diagnostic":&diagnostic[..end], "evidence_prefix":prefix,
                    "evidence_bytes":bytes, "retry_safe":false,
                }).to_string();
            }
            return clip_runtime_error(&text);
        }
        if text.len() > MAX_ERROR_TEXT_BYTES {
            // Error frames stay small, but settled helper evidence belongs
            // in the existing bounded content/artifact path before clipping.
            if text.contains("\nHelper ")
                && let Some(state) = scope.get_slot::<RuntimeState>()
            {
                state.emit_output(FunctionCallOutputContentItem::InputText { text: text.clone() });
            }
            return clip_runtime_error(&text);
        }
        text
    });
    let _ = event_tx.send(RuntimeEvent::Result {
        stored_value_writes,
        output_loss: scope
            .get_slot::<RuntimeState>()
            .and_then(|state| state.output_admission.output_loss()),
        error_text,
    });
}
