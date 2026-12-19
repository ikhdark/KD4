//! The isolate loop evaluates one admitted cell and pumps its commands.
//! Output callbacks convert JS arguments, projection formats tool values,
//! and admission accounts for encoded bytes until the actor releases them.

mod callbacks;
mod causal;
mod completion;
mod display_metrics;
mod globals;
mod module_loader;
mod observation_callbacks;
mod output_admission;
mod output_callbacks;
mod output_projection;
mod startup;
mod storage_callbacks;
mod stored_values;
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
use completion::CompletionState;
use completion::capture_scope_send_error;
use completion::completion_state;
use completion::send_result;
pub(crate) use output_admission::MAX_BUFFERED_OUTPUT_BYTES;
pub(crate) use output_admission::OutputAdmission;
pub(crate) use startup::prewarm_runtime;
pub(crate) use startup::spawn_runtime_with_catalog;
pub(crate) use stored_values::DEFAULT_LIST_KEYS_LIMIT;
pub use stored_values::MAX_LIST_KEYS_LIMIT;
pub(crate) use stored_values::MAX_SESSION_STORED_VALUES;
pub(crate) use stored_values::MAX_STORED_WRITES;
pub(crate) use stored_values::MAX_SESSION_STORED_VALUE_BYTES;
pub(crate) use stored_values::StoredValue;
pub(crate) use stored_values::apply_stored_value_writes;
use stored_values::stored_value_entry_bytes;
pub(crate) use stored_values::stored_value_limit_message;
pub(crate) use stored_values::stored_values_with_writes_within_limits;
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

    match completion_state(scope, pending_promise.as_ref()) {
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
                    } = completion_state(scope, pending_promise.as_ref())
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
        match completion_state(scope, pending_promise.as_ref()) {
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
