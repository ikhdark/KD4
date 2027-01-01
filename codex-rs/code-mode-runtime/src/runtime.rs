//! The isolate loop evaluates one admitted cell and pumps its commands.
//! Output callbacks convert JS arguments, projection formats tool values,
//! and admission accounts for encoded bytes until the actor releases them.

mod callbacks;
mod causal;
mod completion;
mod display_metrics;
mod globals;
mod heap_guard;
mod host_response;
mod isolate_custody;
mod json_byte_counter;
mod module_loader;
mod observation_callbacks;
mod output_admission;
mod opened_images;
mod output_callbacks;
mod output_projection;
mod own_edits;
mod printed_outputs;
mod receipt_status;
mod regex_escapes;
mod result_shapes;
mod startup;
mod storage_callbacks;
mod stored_functions;
mod stored_values;
mod text_encoding;
mod tool_catalog;
mod value;

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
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
use completion::finish_if_settled;
use completion::send_result;
use completion::send_scope_result;
pub(crate) use output_admission::MAX_BUFFERED_OUTPUT_BYTES;
pub(crate) use output_admission::OutputAdmission;
pub(crate) use startup::prewarm_runtime;
pub(crate) use startup::spawn_runtime_with_catalog;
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
pub(crate) use isolate_custody::RuntimeStartGate;
pub(crate) use isolate_custody::RuntimeTerminationHandle;
pub(crate) use json_byte_counter::JsonByteCounter;
use isolate_custody::StartupIsolateHandle;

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
    Terminate,
}

#[derive(Debug)]
pub(crate) enum RuntimeEvent {
    Started,
    ContentItem {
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
    NestedParentJoined {
        runtime_tool_call_id: String,
        suspended_at: Instant,
        resumed_at: Instant,
    },
    NestedParentUnavailable {
        runtime_tool_call_id: String,
        reason: codex_code_mode_protocol::host::NestedParentGap,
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
    task_failure_handler: TaskFailureHandler,
}

// Historical observations only. Scoped to one runtime session, never persisted,
// never a substitute for live file admission or a patch manifest.
#[derive(Default)]
pub(crate) struct SessionEvidence {
    /// Exact file revisions by framed key, with digest and text.
    revisions: VecDeque<(String, String, Arc<str>)>,
    /// Small facts a helper noted in an earlier cell, oldest first.
    facts: VecDeque<(String, String)>,
}
pub(crate) type Preimages = Arc<Mutex<SessionEvidence>>;

struct RuntimeConfig {
    worker_scratch: Option<String>,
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
    output_projector: v8::Global<v8::Function>,
    unhandled_rejections: Vec<v8::Global<v8::Promise>>,
    untracked_rejections: usize,
    stored_values: HashMap<String, StoredValue>,
    preimages: Preimages,
    total_stored_value_bytes: usize,
    stored_value_writes: HashMap<String, StoredValue>,
    storage_limit_rejected: bool,
    script_failure: Option<completion::ScriptFailure>,
    /// Calls above the limit of running ones, in the order the script made them.
    queued_calls: VecDeque<(String, RuntimeEvent)>,
    at_cell_end: Option<v8::Global<v8::Function>>,
    /// Why the last `resolve_tool` of the script found nothing.
    unresolved_tool: Option<JsonValue>,
    edit_source: Option<String>,
    command_exits: callbacks::CommandExits,
    result_shapes: result_shapes::ResultShapes,
    printed_outputs: printed_outputs::PrintedOutputs,
    opened_images: opened_images::OpenedImages,
    stored_value_reads: Option<HashSet<String>>,
    enabled_tools: Arc<EnabledToolCatalog>,
    next_tool_call_id: u64,
    tool_functions: HashMap<usize, v8::Global<v8::Function>>,
    default_tool_timeout_ms: u64,
    tool_call_id: String,
    output_admission: Arc<OutputAdmission>,
}

/// Calls that run at the same time. Further ones wait for a free place.
pub(crate) const MAX_OUTSTANDING_CALLBACKS_PER_CELL: usize = 128;
const MAX_ADMITTED_CALLBACKS_PER_CELL: usize = 4096;

impl RuntimeState {
    const UNAVAILABLE: &str = "runtime state unavailable";

    pub(super) fn can_admit_callback(&self) -> bool {
        self.pending_tool_calls.len() < MAX_ADMITTED_CALLBACKS_PER_CELL
    }

    /// Sends a call that is already in `pending_tool_calls`, or queues it while too many run.
    /// False means that the cell is gone.
    pub(super) fn dispatch_or_queue(&mut self, id: &str, call: RuntimeEvent) -> bool {
        if self.pending_tool_calls.len() - self.queued_calls.len() > MAX_OUTSTANDING_CALLBACKS_PER_CELL {
            self.queued_calls.push_back((id.to_owned(), call));
            return true;
        }
        self.event_tx.send(call).is_ok()
    }

    /// A settled call left its place to the oldest queued one.
    pub(super) fn dispatch_queued_call(&mut self) {
        if let Some((_, call)) = self.queued_calls.pop_front() {
            let _ = self.event_tx.send(call);
        }
    }

    pub(super) fn drop_queued_calls(&mut self) {
        for (id, _) in self.queued_calls.drain(..) {
            self.pending_tool_calls.remove(&id);
        }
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
            command_tx: runtime_command_tx,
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
    let total_stored_value_bytes = config
        .stored_values
        .values()
        .fold(0usize, |total, stored| total.saturating_add(stored.bytes));
    scope.set_slot(RuntimeState {
        event_tx: event_tx.clone(),
        causal: causal::Capture::default(),
        monotonic_origin: std::time::Instant::now(),
        pending_tool_calls: HashMap::new(),
        output_projector: projector,
        unhandled_rejections: Vec::new(),
        untracked_rejections: 0,
        stored_values: config.stored_values,
        preimages: config.preimages,
        total_stored_value_bytes,
        stored_value_writes: HashMap::new(),
        storage_limit_rejected: false,
        script_failure: None,
        queued_calls: VecDeque::new(),
        at_cell_end: None,
        unresolved_tool: None,
        edit_source: None,
        command_exits: callbacks::CommandExits::new(&config.source),
        result_shapes: result_shapes::ResultShapes::default(),
        printed_outputs: printed_outputs::PrintedOutputs::default(),
        opened_images: opened_images::OpenedImages::default(),
        stored_value_reads: Some(HashSet::new()),
        enabled_tools: config.enabled_tools,
        next_tool_call_id: 1,
        tool_functions: HashMap::new(),
        default_tool_timeout_ms: config.default_tool_timeout_ms,
        tool_call_id: config.tool_call_id,
        output_admission: config.output_admission,
    });

    causal::install(scope);
    if let Err(error_text) = globals::install_globals(scope, helpers, config.worker_scratch.as_deref()) {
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
        // The loader already kept the text of a cell it had to repair.
        state.edit_source.get_or_insert(config.source);
    }
    let pending_promise = match evaluation {
        Ok(pending_promise) => pending_promise,
        Err(error_text) => {
            send_scope_result(scope, &event_tx, Some(error_text));
            return;
        }
    };

    if finish_if_settled(scope, &event_tx, pending_promise.as_ref()) {
        return;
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
        let received = match completion::remaining_settle_time(scope) {
            Some(remaining) => command_rx.recv_timeout(remaining),
            None => command_rx.recv().map_err(|_| std_mpsc::RecvTimeoutError::Disconnected),
        };
        let command = match received {
            Ok(command) => command,
            Err(std_mpsc::RecvTimeoutError::Disconnected) => break,
            Err(std_mpsc::RecvTimeoutError::Timeout) => {
                if finish_if_settled(scope, &event_tx, pending_promise.as_ref()) {
                    return;
                }
                continue;
            }
        };
        let wait = suspended_at.map(|suspended_at| (suspended_at, Instant::now()));
        if let RuntimeCommand::ToolResponse { id, .. }
        | RuntimeCommand::ToolError { id, .. }
        | RuntimeCommand::ToolResponseAfterDeadline { id, .. } = &command
            && let Some(state) = scope.get_slot_mut::<RuntimeState>()
        {
            state.causal.waking(Some(id));
        }
        let settlement = match command {
            RuntimeCommand::Terminate => break,
            RuntimeCommand::ToolResponse { id, result } => {
                tracing::info!(event.name = "codex.code_mode_nested_tool.runtime_receive",
                    runtime_tool_call_id = %id, transport_outcome = "completed",
                    endpoint = "runtime_command_received", "runtime received nested result");
                module_loader::resolve_tool_response(scope, id, Ok(result), None)
            }
            // ToolError can also carry a synthetic wrapper timeout or cancellation.
            RuntimeCommand::ToolError { id, error_text } => {
                tracing::info!(event.name = "codex.code_mode_nested_tool.runtime_receive",
                    runtime_tool_call_id = %id, transport_outcome = "failed",
                    endpoint = "runtime_command_received", "runtime received nested error");
                module_loader::resolve_tool_response(scope, id, Err(error_text), None)
            }
            RuntimeCommand::ToolResponseAfterDeadline { id, result, error_text } => {
                module_loader::resolve_tool_response(scope, id, Err(error_text), Some(result))
            }
        };
        let settled_tool_call = match settlement {
            Ok(settled) => settled,
            Err(error_text) => {
                send_scope_result(scope, &event_tx, Some(error_text));
                return;
            }
        };

        // Commit a measured wake at successful settlement. A termination at
        // the microtask checkpoint does not undo the command receipt that
        // resumed the script.
        if let Some((runtime_tool_call_id, outcome)) = settled_tool_call {
            let unavailable = if scope.is_execution_terminating() {
                Some(codex_code_mode_protocol::host::NestedParentGap::Cancelled)
            } else if let Some((suspended_at, resumed_at)) = wait {
                tracing::debug!(
                    event.name = "codex.code_mode_nested_tool.runtime_parent_join",
                    runtime_tool_call_id = %runtime_tool_call_id,
                    outcome = ?outcome,
                    "nested tool settlement woke the pending module"
                );
                let _ = event_tx.send(RuntimeEvent::NestedParentJoined {
                    runtime_tool_call_id: runtime_tool_call_id.clone(),
                    suspended_at,
                    resumed_at,
                });
                None
            } else {
                Some(codex_code_mode_protocol::host::NestedParentGap::NoPendingSuspension)
            };
            if let Some(reason) = unavailable {
                let _ = event_tx.send(RuntimeEvent::NestedParentUnavailable { runtime_tool_call_id, reason });
            }
        }
        scope.perform_microtask_checkpoint();
        if let Some(state) = scope.get_slot_mut::<RuntimeState>() {
            state.causal.waking(None);
        }
        if finish_if_settled(scope, &event_tx, pending_promise.as_ref()) {
            return;
        }

        if let Some(promise) = pending_promise.as_ref() {
            let promise = v8::Local::new(scope, promise);
            if promise.state() != v8::PromiseState::Pending {
                pending_promise = None;
            }
        }
    }
}
