mod delegate;
mod delivery_recovery;
mod execute_handler;
pub(crate) mod execute_spec;
mod operation_evidence;
mod response_adapter;
mod wait_handler;
pub(crate) mod wait_spec;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

use codex_code_mode::CellId;
use codex_code_mode::CodeModeNestedToolCall;
use codex_code_mode::CodeModeSession;
use codex_code_mode::CodeModeSessionProvider;
use codex_code_mode::CodeModeToolKind;
use codex_code_mode::NestedCancellation;
use codex_code_mode::RuntimeResponse;
use codex_protocol::items::DynamicToolCallItem;
use codex_protocol::items::DynamicToolCallStatus;
use codex_protocol::items::TurnItem;
use codex_protocol::models::FunctionCallOutputContentItem;
use futures::FutureExt;
use serde::Serialize;
use serde_json::Value as JsonValue;
use sha2::Digest;
use sha2::Sha256;
use tokio::sync::OnceCell;

use crate::FunctionCallError;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use crate::session::turn_execution::CodeModeToolResult;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::RequiredToolTerminalCause;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::context::ToolPayload;
use crate::tools::effective_tool_mode;
use crate::tools::parallel::ToolCallRuntime;
use crate::tools::parallel::required_tool_error_terminal_cause;
use crate::tools::parallel::required_tool_terminal_cause;
use crate::tools::router::ToolCall;
use crate::tools::router::ToolCallSource;
use codex_protocol::openai_models::ToolMode;
use codex_tools::ToolName;
use codex_tools::ToolOutputOutcome;
use codex_tools::ToolOutputOutcomeContext;
use codex_tools::ToolOutputSkipDisposition;
use codex_tools::can_request_original_image_detail;
use codex_tools::sanitize_original_image_detail as sanitize_image_detail_items;
use codex_utils_output_truncation::OutputOutcome;
use codex_utils_output_truncation::TruncationPolicy;
use codex_utils_output_truncation::resolve_output_limits;

use delegate::CodeModeDispatchBroker;
use delegate::CodeModeDispatchWorker;
use delivery_recovery::DeliveryArtifactCoverage;
use delivery_recovery::delivery_recovery_refusal;
pub(crate) use execute_handler::CodeModeExecuteHandler;
use response_adapter::into_function_call_output_content_items;
pub(crate) use wait_handler::CodeModeWaitHandler;
pub(crate) use wait_handler::NESTED_DEFAULT_POLL;

pub(crate) const PUBLIC_TOOL_NAME: &str = codex_code_mode::PUBLIC_TOOL_NAME;
pub(crate) const WAIT_TOOL_NAME: &str = codex_code_mode::WAIT_TOOL_NAME;
/// Receipt custody remains with the broker until the carrier's owned history
/// commit has published its result. Formatting is not an acknowledgment.
#[derive(Debug)]
pub(crate) struct PendingContinuationAcknowledgment {
    pub(crate) owner_key: String,
    pub(crate) receipts: Vec<codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt>,
}

const FAILED_CELL_ITEM_NAMESPACE: &str = "codex.internal";
const FAILED_CELL_ITEM_TOOL: &str = "code_mode_cell";
/// Essential-inline marker: the model-visible packet omits output that the
/// canonical artifact retains, so admission must name that artifact.
pub(crate) const VISIBLE_OUTPUT_TRUNCATED_KEY: &str = "visible_output_truncated";

/// Process exit is not output completion: a terminal command can still own a
/// drainable pipe and must keep its handle in rendering and history admission.
pub(crate) fn command_owns_work(state: &JsonValue) -> bool {
    state["session_id"].as_u64().is_some()
        && (state["process_exited"] != true || state["output_complete"] == false)
}

/// Returns true for the un-namespaced code-mode `exec` tool.
pub(crate) fn is_exec_tool_name(tool_name: &ToolName) -> bool {
    tool_name.namespace.is_none() && tool_name.name == PUBLIC_TOOL_NAME
}

/// Both entry points orchestrate nested tools, which own their workspace gates
/// and output projection independently of the outer code-mode packet.
pub(crate) fn is_orchestration_tool_name(tool_name: &ToolName) -> bool {
    tool_name.namespace.is_none()
        && matches!(tool_name.name.as_str(), PUBLIC_TOOL_NAME | WAIT_TOOL_NAME)
}

#[derive(Clone)]
pub(crate) struct ExecContext {
    pub(super) session: Arc<Session>,
    pub(super) turn: Arc<TurnContext>,
}

pub(crate) struct CodeModeService {
    session: OnceCell<Arc<dyn CodeModeSession>>,
    recovery_path: Option<std::path::PathBuf>,
    session_provider: Arc<dyn CodeModeSessionProvider>,
    availability: Result<(), String>,
    unavailable_warning_emitted: AtomicBool,
    /// The model step that received the runtime-replacement notice.
    replacement_step: Mutex<std::sync::Weak<StepContext>>,
    dispatch_broker: Arc<CodeModeDispatchBroker>,
    packet_admission: Mutex<CodeModePacketAdmission>,
    receipt_capacity: Arc<tokio::sync::Semaphore>,
    cell_parent_call_ids: Mutex<HashMap<String, String>>,
    shutting_down: AtomicBool,
}

#[derive(Default)]
struct CodeModePacketAdmission {
    cells: HashMap<String, CodeModePacketMetrics>,
    terminal_cells: HashMap<String, CodeModePacketMetrics>,
    // Closed cells release execution state, not unresolved evidence. Keep only
    // exact recovery descriptors; the artifact owner retains the actual bytes.
    closed_recovery: HashMap<String, Vec<HashMap<String, DeliveryArtifactCoverage>>>,
    // By turn: the latest answer refused only for pending evidence recovery.
    retained_answers: HashMap<String, RetainedDeliveryAnswer>,
}

impl CodeModePacketAdmission {
    /// Move a sealed cell's packet back into `cells`. Callers that then read
    /// `cells` must do so under the same guard; otherwise a concurrent seal can
    /// move the packet back to `terminal_cells` in between.
    fn restore_terminal(&mut self, cell_id: &str) {
        if let Some(packet) = self.terminal_cells.remove(cell_id) {
            self.cells.insert(cell_id.to_string(), packet);
        }
    }

    fn metrics(&self, cell_id: &str) -> Option<&CodeModePacketMetrics> {
        self.cells.get(cell_id).or_else(|| self.terminal_cells.get(cell_id))
    }

    fn metrics_mut(&mut self, cell_id: &str) -> Option<&mut CodeModePacketMetrics> {
        if self.cells.contains_key(cell_id) {
            self.cells.get_mut(cell_id)
        } else {
            self.terminal_cells.get_mut(cell_id)
        }
    }
}

/// A finished answer whose delivery waited only on evidence recovery. Once the
/// evidence is recovered, a deliver cell that prints nothing delivers it
/// unchanged, so the model does not compose the same answer twice.
struct RetainedDeliveryAnswer {
    delivery: execute_handler::ValidatedDelivery,
    schema: Option<Arc<crate::session::turn_context::PreparedOutputSchema>>,
    input_activity: tokio::sync::watch::Receiver<crate::session::InputQueueActivity>,
}

type PacketRetentionTail = futures::future::Shared<futures::future::BoxFuture<'static, ()>>;

struct PacketArchiveReservation {
    pending: Arc<std::sync::atomic::AtomicUsize>,
    _cell_permit: Option<Arc<tokio::sync::OwnedSemaphorePermit>>,
}

impl Drop for PacketArchiveReservation {
    fn drop(&mut self) {
        self.pending.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct CodeModePacketMetrics {
    receipt_permit: Option<Arc<tokio::sync::OwnedSemaphorePermit>>,
    archive_tail: Option<PacketRetentionTail>,
    archive_pending: Option<Arc<std::sync::atomic::AtomicUsize>>,
    terminal_parent_call_id: Option<String>,
    retention_tail: Option<PacketRetentionTail>,
    turn_id: Option<String>,
    delivery_retired: bool,
    output_budget: Option<usize>,
    output_budget_explicit: bool,
    delivery_intent: Option<CodeModeDeliveryIntent>,
    delivery_blocked: bool,
    pending_delivery_observations: std::collections::HashSet<(u32, uuid::Uuid)>,
    delivery_recovery: HashMap<String, DeliveryArtifactCoverage>,
    command_states: Vec<JsonValue>,
    next_nested_ordinal: usize,
    // Cumulative owner proof, independent of bounded packet presentation.
    settled_no_effect_calls: usize,
    post_tool_use_feedback: Vec<FunctionCallOutputContentItem>,
    nested_results: Vec<CodeModeNestedResultEvidence>,
    nested_recovery: std::collections::BTreeMap<usize, JsonValue>,
    inline_recovery_bytes: usize,
    recovery_metadata_bytes: usize,
    pending_recovery_metadata: std::collections::BTreeMap<usize, usize>,
    /// Owner-backed identities of submitted calls that have not settled. Carried
    /// across packets like their reservations, so a terminal packet can name
    /// work the script stopped waiting for.
    pending_call_identities: std::collections::BTreeMap<usize, PendingNestedCall>,
    settled_call_transitions: Vec<JsonValue>,
    /// Settled outcomes the script never observed: its wait was cancelled
    /// (wrapper deadline or cell end) and it saw only an error.
    unobserved_settlements: Vec<FunctionCallOutputContentItem>,
    omitted_unobserved_settlement_count: usize,
    omitted_nested_result_count: usize,
    first_required_terminal: Option<CodeModeNestedTerminal>,
    /// `read_tool_output` recoveries completed in this cell since its last
    /// delivered packet. That delivery is the only projection the recovered
    /// evidence crosses after its own bounded read.
    tool_output_recovery_count: u32,
}

#[derive(Clone)]
struct PendingNestedCall {
    identity: JsonValue,
    dispatch: Arc<crate::tools::context::ToolDispatchState>,
    last_observation: Option<JsonValue>,
    native_read_without_hooks: bool,
}

struct CodeModeDeliveryIntent {
    turn_id: String,
    input_activity: tokio::sync::watch::Receiver<crate::session::InputQueueActivity>,
    schema: Option<Arc<crate::session::turn_context::PreparedOutputSchema>>,
    limit: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct CodeModeNestedTerminal {
    ordinal: usize,
    cause: RequiredToolTerminalCause,
    message: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
struct CodeModeNestedResultEvidence {
    failed: bool,
    #[serde(skip)]
    command_state: Option<JsonValue>,
    #[serde(skip)]
    output_fingerprints: Vec<(String, usize, [u8; 32])>,
    #[serde(skip)]
    printed_read_projection: Option<String>,
    #[serde(skip)]
    failure_identity: Option<JsonValue>,
    #[serde(skip)]
    delivery_observation: Option<DeliveryObservation>,
    #[serde(skip)]
    ordinal: usize,
    call_id: String,
    parent_call_id: Option<String>,
    parent_cell_id: String,
    runtime_tool_call_id: String,
    tool_name: String,
    output: String,
    output_truncated: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DeliveryObservation {
    CancelledPassiveWait((u32, uuid::Uuid)),
    CollectedTerminalStreams((u32, uuid::Uuid)),
}

struct CodeModePacketReceipt {
    command_states: Vec<JsonValue>,
    post_tool_use_feedback: Vec<FunctionCallOutputContentItem>,
    nested_results: Vec<CodeModeNestedResultEvidence>,
    nested_recovery: std::collections::BTreeMap<usize, JsonValue>,
    omitted_nested_result_count: usize,
    first_required_terminal: Option<CodeModeNestedTerminal>,
    tool_output_recovery_count: u32,
    output_budget: Option<usize>,
    output_budget_explicit: bool,
    unsettled_nested_calls: Vec<JsonValue>,
    nested_call_transitions: Vec<JsonValue>,
    unobserved_settlements: Vec<FunctionCallOutputContentItem>,
    omitted_unobserved_settlement_count: usize,
    /// Nested calls this cell has admitted so far; zero proves none ever started.
    nested_calls_admitted: usize,
    settled_no_effect_calls: usize,
}

struct BoundedJsonWriter {
    bytes: Vec<u8>,
    tail: std::collections::VecDeque<u8>,
    total_bytes: usize,
    limit: usize,
    tail_limit: usize,
}

impl BoundedJsonWriter {
    fn new(limit: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(limit.min(128)),
            tail: std::collections::VecDeque::new(),
            total_bytes: 0,
            limit,
            tail_limit: 0,
        }
    }

    #[expect(
        clippy::expect_used,
        reason = "Bytes are validated and truncated to the valid UTF-8 prefix immediately before conversion"
    )]
    fn finish(self) -> (String, bool, usize) {
        let mut bytes = self.bytes;
        let mut truncated = self.total_bytes > bytes.len();
        if let Err(error) = std::str::from_utf8(&bytes) {
            bytes.truncate(error.valid_up_to());
            truncated = true;
        }
        (
            String::from_utf8(bytes).expect("validated UTF-8 prefix"),
            truncated,
            self.total_bytes,
        )
    }
}

impl std::io::Write for BoundedJsonWriter {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.total_bytes = self.total_bytes.saturating_add(buffer.len());
        let remaining = self.limit.saturating_sub(self.bytes.len());
        self.bytes
            .extend_from_slice(&buffer[..buffer.len().min(remaining)]);
        if self.tail_limit != 0 {
            let buffer = &buffer[buffer.len().saturating_sub(self.tail_limit)..];
            let discard = (self.tail.len() + buffer.len()).saturating_sub(self.tail_limit);
            self.tail.drain(..discard);
            self.tail.extend(buffer);
        }
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn bounded_serialized_json(value: &JsonValue) -> (String, bool, usize) {
    let mut writer = BoundedJsonWriter::new(MAX_RETAINED_NESTED_RESULT_BYTES);
    if serde_json::to_writer(&mut writer, value).is_err() {
        return (
            "<nested result could not be serialized>".to_string(),
            false,
            0,
        );
    }
    writer.finish()
}

/// Retain a *failed* nested result within the same byte budget, keeping both
/// ends of the message instead of only its head.
///
/// The harness composes a rejection as cause-then-remedy: "Validation busy:
/// holder command ... Resume the existing operation rather than relaunching",
/// "unable to read ...\nPossible existing paths (not verified replacements):
/// ...", "Reason: PowerShell reported invalid script syntax ... Use: Correct
/// the script syntax". A head-only bound keeps the cause and drops the remedy,
/// so the model is told what went wrong with no stated way forward.
///
/// Saved sessions show this is the common case, not an edge case: of 96
/// recorded failed nested entries, 70 were truncated with no remedy text left
/// and `recovery_available: false`.
///
/// The budget is unchanged. Successful results keep the existing head-only
/// behaviour: their tail is ordinary payload, not guidance.
fn bounded_failed_nested_json(value: &JsonValue) -> (String, bool, usize) {
    let budget = failure_excerpt_budget(MAX_RETAINED_NESTED_RESULT_BYTES);
    let mut writer = BoundedJsonWriter::new(MAX_RETAINED_NESTED_RESULT_BYTES);
    writer.tail_limit = budget.1;
    if serde_json::to_writer(&mut writer, value).is_err() {
        return (
            "<nested result could not be serialized>".to_string(),
            false,
            0,
        );
    }
    if writer.total_bytes <= writer.limit {
        return writer.finish();
    }
    let mut tail = std::mem::take(&mut writer.tail);
    // The tail may start in the middle of a UTF-8 byte sequence. The
    // serializer's complete stream is UTF-8, so only that prefix can be invalid.
    let bytes = tail.make_contiguous();
    let start = bytes.iter().take_while(|byte| (**byte & 0b1100_0000) == 0b1000_0000).count();
    let tail = std::str::from_utf8(&bytes[start..]).unwrap_or_default();
    let (head, _, total) = writer.finish();
    let head_end = floor_char_boundary(&head, budget.0);
    (format!("{}{ELISION}{tail}", &head[..head_end]), true, total)
}

fn bounded_failed_nested_text(full: &str) -> (String, bool, usize) {
    if full.len() <= MAX_RETAINED_NESTED_RESULT_BYTES {
        return (full.to_string(), false, full.len());
    }
    // Spend the budget on a head and a tail with an explicit elision between
    // them. The result is deliberately not valid JSON: it is a diagnostic
    // projection, and the recovery directory remains the structured route.
    let (head_budget, tail_budget) = failure_excerpt_budget(MAX_RETAINED_NESTED_RESULT_BYTES);
    let head_end = floor_char_boundary(full, head_budget);
    let tail_start = ceil_char_boundary(full, full.len().saturating_sub(tail_budget));
    if tail_start <= head_end {
        return (
            full[..floor_char_boundary(full, MAX_RETAINED_NESTED_RESULT_BYTES)].to_string(),
            true,
            full.len(),
        );
    }
    (
        format!("{}{ELISION}{}", &full[..head_end], &full[tail_start..]),
        true,
        full.len(),
    )
}

fn failure_excerpt_budget(limit: usize) -> (usize, usize) {
    let budget = limit.saturating_sub(ELISION.len());
    (budget / 2, budget - budget / 2)
}

/// Marks where the middle of a bounded failure message was removed.
const ELISION: &str = "… [middle omitted; see nested_result_recovery_directory] …";

/// Clamp `index` to `text` and move it down to a character boundary, so a slice
/// never splits a multi-byte character.
fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn ceil_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while index < text.len() && !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

const MAX_RETAINED_NESTED_RESULTS: usize = 2;
const MAX_RETAINED_NESTED_RESULT_BYTES: usize = 1_024;
const MAX_RETAINED_FAILURE_IDENTITY_BYTES: usize = 16 * 1_024;
// Bounded receipts for nested work the script stopped waiting for.
const MAX_UNOBSERVED_SETTLEMENTS: usize = 8;
const MAX_LISTED_UNSETTLED_NESTED_CALLS: usize = 16;
// Diagnostic previews are not a storage threshold. Retain ordinary native
// results in the packet; spill only when its aggregate recovery budget is full.
const MAX_INLINE_PACKET_RECOVERY_BYTES: usize = 1024 * 1024;
// Full results already spill through the artifact owner. Reserve space for
// their recovery descriptors too, before dispatch can create another effect.
const MAX_PACKET_RECOVERY_METADATA_BYTES: usize = 8 * 1024 * 1024;
const PACKET_RECOVERY_METADATA_BASE_BYTES: usize = 8 * 1024;
const MAX_FAILED_CELL_ERROR_BYTES: usize = 4_096;
const FAILED_CELL_ERROR_TRUNCATION_MARKER: &str = "\n… [truncated]";
const APPLY_PATCH_ENVELOPE_MARKER: &str = "*** Begin Patch";
const RUNTIME_REPLACED_EARLIER_IN_STEP: &str = "This cell did not run: an earlier `exec` call in this response reported that the Code Mode runtime was replaced and its stored values were lost. Read that result, then run the cell again.";

impl CodeModeService {
    pub(crate) fn new(session_provider: Arc<dyn CodeModeSessionProvider>) -> Self {
        let dispatch_broker = Arc::new(CodeModeDispatchBroker::new());
        let availability = session_provider.availability();
        Self {
            session: OnceCell::new(),
            recovery_path: None,
            session_provider,
            availability,
            unavailable_warning_emitted: AtomicBool::new(false),
            replacement_step: Mutex::new(std::sync::Weak::new()),
            dispatch_broker,
            packet_admission: Mutex::new(CodeModePacketAdmission::default()),
            receipt_capacity: Arc::new(tokio::sync::Semaphore::new(256)),
            cell_parent_call_ids: Mutex::new(HashMap::new()),
            shutting_down: AtomicBool::new(false),
        }
    }

    pub(crate) fn with_recovery_path(mut self, path: impl AsRef<std::path::Path>) -> Self {
        self.recovery_path = Some(path.as_ref().to_path_buf());
        self
    }

    pub(crate) fn session_provider(&self) -> Arc<dyn CodeModeSessionProvider> {
        Arc::clone(&self.session_provider)
    }

    /// Whether cells can run at all. Checked once: an unavailable host makes
    /// ordinary Code Mode turns use direct tools instead.
    pub(crate) fn is_available(&self) -> bool {
        self.availability.is_ok()
    }

    /// Returns the unavailability warning the first time it is requested.
    pub(crate) fn take_unavailable_warning(&self, tool_mode: ToolMode) -> Option<String> {
        let error = self.availability.as_ref().err()?;
        let behavior = match tool_mode {
            ToolMode::Direct => "Falling back to direct tools",
            ToolMode::CodeMode | ToolMode::CodeModeOnly => "Code mode will fail closed",
        };
        (!self.unavailable_warning_emitted.swap(true, Ordering::Relaxed)).then(|| {
            format!(
                "Code Mode is unavailable because {error}. {behavior}; check that the matching `codex-code-mode-host` is installed and Code Mode is permitted."
            )
        })
    }


    /// Runs a cell the model requested in `step_context`. Once one cell of a
    /// step receives the runtime-replacement notice, the step's later cells
    /// were written without seeing it, so they do not run either.
    pub(crate) async fn execute_for_step(
        &self,
        request: codex_code_mode::ExecuteRequest,
        step_context: &Arc<StepContext>,
    ) -> Result<codex_code_mode::StartedCell, String> {
        self.seal_completed_cells();
        // Terminal custody cannot grow without bound when callers abandon
        // yielded cells. Refuse only new execution; never evict known effects.
        let permit = Arc::clone(&self.receipt_capacity).try_acquire_owned().map_err(|_| {
            "Code Mode has 256 unobserved cells; use wait on returned cell IDs to collect their receipts before starting new work. No new cell started.".to_string()
        })?;
        let replaced_earlier_in_step = self
            .replacement_step
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .upgrade()
            .is_some_and(|step| Arc::ptr_eq(&step, step_context));
        if replaced_earlier_in_step {
            return Err(RUNTIME_REPLACED_EARLIER_IN_STEP.to_string());
        }
        // Worker construction does not make the runtime ready. Measure the
        // actual shared initialization wait, including cancelled waiters.
        let readiness = step_context
            .turn
            .turn_timing_state
            .begin_local_phase(crate::turn_timing::TurnLocalPhase::ExecutorReadinessWait);
        let session = self.session().await;
        drop(readiness);
        let result = match session {
            Ok(session) => session.execute(request).await,
            Err(error) => Err(error),
        };
        if matches!(&result, Err(error) if error == codex_code_mode::RUNTIME_REPLACED_NOTICE) {
            *self
                .replacement_step
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Arc::downgrade(step_context);
        }
        if let Ok(started) = &result {
            self.packet_admission.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                .cells.entry(started.cell_id.to_string()).or_default().receipt_permit = Some(Arc::new(permit));
        }
        result
    }

    pub(crate) async fn wait(
        &self,
        mut request: codex_code_mode::WaitRequest,
    ) -> Result<codex_code_mode::WaitOutcome, String> {
        self.seal_completed_cells();
        self.restore_terminal_packet(request.cell_id.as_str());
        request.recovery =
            self.recovery_path
                .clone()
                .map(|path| codex_code_mode::ReceiptRecovery {
                    path,
                    terminal_only: false,
                });
        self.session().await?.wait(request).await
    }

    pub(crate) async fn wait_for_decision(
        &self,
        cell_id: codex_code_mode::CellId,
    ) -> Result<codex_code_mode::WaitOutcome, String> {
        self.wait(codex_code_mode::WaitRequest {
            recovery: None,
            cell_id,
            yield_time_ms: codex_code_mode::OWNER_HELD_DECISION_YIELD_TIME_MS,
        })
        .await
    }

    /// Starts the code-mode host before the first turn needs it so the first
    /// cell does not pay for isolate and host startup. It also loads the model
    /// tokenizer vocabulary, a per-process cost (about 70-90 ms measured
    /// offline) that the first cell's result projection otherwise pays when its
    /// output is too large for the byte shortcut. Neither runs cell code, takes
    /// a cell id, or spends output budget.
    pub(crate) async fn prewarm(&self) -> Result<(), String> {
        // Detached: the load completes even if this prewarm is cancelled. A
        // projection that needs the vocabulary meanwhile waits on this single
        // process-wide load rather than repeating it.
        drop(tokio::task::spawn_blocking(
            codex_utils_output_truncation::warm_model_tokenizer,
        ));
        self.session().await.map(|_| ())
    }


    pub(crate) async fn terminate(
        &self,
        cell_id: CellId,
    ) -> Result<codex_code_mode::WaitOutcome, String> {
        self.session().await?.terminate(cell_id).await
    }

    async fn terminate_with_interrupt_cause(
        &self,
        cell_id: CellId,
        interrupt_cause: Option<codex_code_mode::CancellationCause>,
    ) -> Result<codex_code_mode::WaitOutcome, String> {
        self.session()
            .await?
            .terminate_with_interrupt_cause(cell_id, interrupt_cause)
            .await
    }

    pub(crate) async fn shutdown(&self) -> Result<(), String> {
        self.shutting_down.store(true, Ordering::Release);
        // Join any initialization already in progress without initializing an unused service.
        match self
            .session
            .get_or_try_init(|| async {
                Err::<Arc<dyn CodeModeSession>, String>(
                    "code mode session is shutting down".to_string(),
                )
            })
            .await
        {
            Ok(session) => session.shutdown().await,
            Err(_) => Ok(()),
        }
    }

    pub(crate) fn mark_cell_ready_for_dispatch(&self, cell_id: &codex_code_mode::CellId) {
        self.dispatch_broker.mark_cell_ready_for_dispatch(cell_id);
    }


    pub(crate) fn bind_cell_environments(&self, cell_id: &CellId, step: &StepContext) {
        self.dispatch_broker
            .bind_cell_environments(cell_id, &step.environments);
        self.dispatch_broker
            .bind_cell_user_intent(cell_id, step.user_intent_epoch);
        self.dispatch_broker
            .bind_cell_plan_sampling(cell_id, step.plan_sampling_revision.clone());
    }

    pub(crate) fn record_cell_parent_call_id(&self, cell_id: &CellId, call_id: &str) {
        self.packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cells
            .entry(cell_id.to_string())
            .or_default();
        self.cell_parent_call_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(cell_id.to_string(), call_id.to_string());
    }

    fn seal_completed_cells(&self) {
        for cell_id in self.dispatch_broker.take_closed_cells() {
            let parent = self
                .cell_parent_call_ids
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(cell_id.as_str());
            let mut admission = self
                .packet_admission
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(mut packet) = admission.cells.remove(cell_id.as_str()) {
                packet.terminal_parent_call_id = parent;
                admission.terminal_cells.insert(cell_id.to_string(), packet);
            }
        }
    }

    // This transfers observation custody only. The broker/runtime remain closed
    // and cannot dispatch new actions on behalf of a terminal receipt.
    fn restore_terminal_packet(&self, cell_id: &str) {
        self.packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .restore_terminal(cell_id);
    }

    pub(crate) fn record_output_budget(&self, cell_id: &CellId, budget: Option<usize>, explicit: bool) {
        let mut admission = self
            .packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        admission.restore_terminal(cell_id.as_str());
        if let Some(metrics) = admission.cells.get_mut(cell_id.as_str())
            && budget.is_some()
        {
            metrics.output_budget = budget;
            metrics.output_budget_explicit = explicit;
        }
    }

    /// Gives a `cell_recovery` read's `tokens` room beyond the cell's own
    /// budget, up to the exec ceiling. Kept for the cell like a pragma.
    pub(crate) fn raise_output_budget(&self, cell_id: &str, tokens: usize) {
        if let Some(metrics) = self
            .packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cells
            .get_mut(cell_id)
        {
            let base = metrics
                .output_budget
                .unwrap_or_default()
                .max(codex_code_mode::DEFAULT_MAX_OUTPUT_TOKENS_PER_EXEC_CALL);
            metrics.output_budget = Some(
                base.saturating_add(tokens)
                    .min(codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL),
            );
        }
    }

    /// Attributes a completed in-cell `read_tool_output` recovery to the
    /// cell's next delivered packet. A closed packet is not recreated.
    pub(crate) fn record_packet_tool_output_recovery(&self, cell_id: &str) {
        if let Some(metrics) = self
            .packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cells
            .get_mut(cell_id)
        {
            metrics.tool_output_recovery_count =
                metrics.tool_output_recovery_count.saturating_add(1);
        }
    }

    /// Names a submitted nested call until it settles, so a terminal packet
    /// can report work the script stopped waiting for. A closed packet is not
    /// recreated.
    fn record_packet_call_identity(
        &self,
        cell_id: &CellId,
        ordinal: usize,
        call_id: &str,
        tool_name: &str,
        parent_call_id: Option<&str>,
        runtime_tool_call_id: &str,
        dispatch: Arc<crate::tools::context::ToolDispatchState>,
        native_read_without_hooks: bool,
    ) {
        if let Some(metrics) = self
            .packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cells
            .get_mut(cell_id.as_str())
        {
            metrics.pending_call_identities.insert(
                ordinal,
                PendingNestedCall {
                    identity: serde_json::json!({
                        "call_id": call_id, "tool_name": tool_name,
                        "parent_call_id": parent_call_id, "cell_id": cell_id.as_str(),
                        "runtime_tool_call_id": runtime_tool_call_id,
                    }),
                    dispatch,
                    last_observation: None,
                    native_read_without_hooks,
                },
            );
        }
    }

    /// Queues a settled outcome the script could not observe for the cell's
    /// next packet. Bounded, so a cancellation burst cannot crowd out the
    /// script's own output. A closed packet is not recreated.
    fn record_unobserved_settlement(&self, cell_id: &CellId, settlement: JsonValue) {
        if let Some(metrics) = self
            .packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .metrics_mut(cell_id.as_str())
        {
            if metrics.unobserved_settlements.len() < MAX_UNOBSERVED_SETTLEMENTS {
                metrics
                    .unobserved_settlements
                    .push(FunctionCallOutputContentItem::InputText {
                        text: settlement.to_string(),
                    });
            } else {
                metrics.omitted_unobserved_settlement_count =
                    metrics.omitted_unobserved_settlement_count.saturating_add(1);
            }
        }
    }

    pub(super) fn record_cell_turn(&self, cell_id: &CellId, turn_id: &str) {
        if let Some(metrics) = self
            .packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cells
            .get_mut(cell_id.as_str())
        {
            metrics.turn_id = Some(turn_id.to_string());
        }
    }

    pub(super) fn bind_cell_delivery_turn(&self, cell_id: &CellId, turn: &TurnContext) {
        // Admission and terminal sealing already share this owner. A late
        // execute registration cannot resurrect a retired turn's obligations.
        if !turn.tool_call_acceptance.try_accept(|| {
            self.record_cell_turn(cell_id, &turn.sub_id);
            true
        }) && let Some(metrics) = self
            .packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cells
            .get_mut(cell_id.as_str())
        {
            metrics.delivery_retired = true;
        }
    }

    pub(crate) fn retire_delivery_turn(&self, turn_id: &str) {
        self.seal_completed_cells();
        let mut admission = self
            .packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        admission.closed_recovery.remove(turn_id);
        admission.retained_answers.remove(turn_id);
        for metrics in admission
            .cells
            .values_mut()
            .filter(|metrics| metrics.turn_id.as_deref() == Some(turn_id))
        {
            metrics.delivery_retired = true;
            metrics.delivery_intent = None;
            metrics.delivery_recovery.clear();
        }
        for metrics in admission.terminal_cells.values_mut().filter(|metrics| metrics.turn_id.as_deref() == Some(turn_id)) {
            metrics.delivery_retired = true;
            metrics.delivery_intent = None;
            metrics.delivery_recovery.clear();
        }
    }

    pub(crate) fn output_budget(&self, cell_id: &str) -> Option<usize> {
        let admission = self.packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        admission.cells.get(cell_id).or_else(|| admission.terminal_cells.get(cell_id)).and_then(|metrics| metrics.output_budget)
    }

    pub(super) fn record_delivery_intent(
        &self,
        cell_id: &CellId,
        turn: &TurnContext,
        input_activity: tokio::sync::watch::Receiver<crate::session::InputQueueActivity>,
    ) {
        if let Some(metrics) = self
            .packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .cells
            .get_mut(cell_id.as_str())
        {
            if metrics.delivery_retired {
                return;
            }
            metrics.delivery_intent = Some(CodeModeDeliveryIntent {
                turn_id: turn.sub_id.clone(),
                input_activity,
                schema: turn.final_output_json_schema.clone(),
                limit: metrics
                    .output_budget
                    .unwrap_or(codex_code_mode::DEFAULT_MAX_OUTPUT_TOKENS_PER_EXEC_CALL),
            });
            metrics.turn_id = Some(turn.sub_id.clone());
        }
    }

    fn delivery_for_response(
        &self,
        cell_id: &CellId,
        turn: &TurnContext,
        response: &RuntimeResponse,
        command_states: &[JsonValue],
    ) -> Result<Option<execute_handler::ValidatedDelivery>, JsonValue> {
        let mut admission = self
            .packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        admission.restore_terminal(cell_id.as_str());
        let CodeModePacketAdmission {
            cells,
            closed_recovery,
            retained_answers,
            ..
        } = &mut *admission;
        let prior_recovery_pending = closed_recovery
            .get(&turn.sub_id)
            .is_some_and(|cells| !cells.is_empty());
        let Some(metrics) = cells.get_mut(cell_id.as_str()) else {
            return Ok(None);
        };
        if metrics.delivery_intent.is_some() {
            // An empty runtime yield can still deliver an owner settlement.
            // Keep its proof so the next wait neither re-drains nor re-emits it.
            metrics.command_states = command_states.iter().cloned().map(|mut state| {
                if let Some(state) = state.as_object_mut() {
                    state.remove("unobserved_settlement_output");
                }
                state
            }).collect();
        }
        if let RuntimeResponse::Yielded { content_items, .. }
        | RuntimeResponse::ExplicitYield { content_items, .. } = response
        {
            // A partial visible answer cannot safely be delivered again, or
            // reconstructed from an incomplete tail. Empty yields retain intent.
            let requested = metrics.delivery_intent.is_some();
            if !content_items.is_empty() {
                metrics.delivery_intent = None;
            }
            return if requested {
                Err(serde_json::json!({"category":if content_items.is_empty() {
                "cell_running" } else { "partial_output" }, "cell_id":cell_id.as_str()}))
            } else {
                Ok(None)
            };
        }
        let Some(intent) = metrics.delivery_intent.take() else {
            return Ok(None);
        };
        let refusal = if intent.turn_id != turn.sub_id {
            Some("turn_changed")
        } else if intent.schema != turn.final_output_json_schema {
            Some("schema_changed")
        } else if intent.input_activity.has_changed().unwrap_or(true) {
            Some("input_changed")
        } else if metrics.delivery_blocked || !metrics.pending_delivery_observations.is_empty() {
            Some("nested_work_failed_or_incomplete")
        } else if !metrics.pending_recovery_metadata.is_empty() {
            // An admitted call whose script-side wait ended (deadline or
            // cancellation) may still be settling. The script finishing is
            // not that call's outcome, so its effects are still unknown.
            Some("nested_work_unsettled")
        } else if prior_recovery_pending
            || metrics
                .delivery_recovery
                .values()
                .any(|coverage| !coverage.recovered())
        {
            Some("evidence_recovery_pending")
        } else if metrics.first_required_terminal.is_some() {
            Some("required_tool_failed")
        } else {
            None
        };
        if let Some(category) = refusal {
            if category == "evidence_recovery_pending" {
                // Explain the existing gate without weakening it. Include prior
                // closed cells so a later delivery can recover the actual gap.
                let mut refusal = delivery_recovery_refusal(
                    metrics.delivery_recovery.iter().chain(
                        closed_recovery
                            .get(&turn.sub_id)
                            .into_iter()
                            .flatten()
                            .flat_map(|cell| cell.iter()),
                    ),
                );
                let limit = intent
                    .limit
                    .min(metrics.output_budget.unwrap_or(intent.limit));
                if let Ok(delivery) = execute_handler::schema_validated_delivery(
                    response,
                    limit,
                    intent.schema.as_deref(),
                ) {
                    retained_answers.clear();
                    retained_answers.insert(
                        turn.sub_id.clone(),
                        RetainedDeliveryAnswer {
                            delivery,
                            schema: intent.schema.clone(),
                            input_activity: intent.input_activity,
                        },
                    );
                }
                if retained_answers.contains_key(&turn.sub_id) {
                    refusal["retained_answer"] = "kept; once recovered, a deliver cell that prints nothing delivers it unchanged. Print a new answer instead if the recovered evidence changes it.".into();
                }
                return Err(refusal);
            }
            return Err(serde_json::json!({"category":category}));
        }
        if let Some(state) = command_states.iter().find(|state| {
            // Absence of a running flag is not terminal proof. The command
            // owner must settle execution and deferred work affirmatively.
            state.get("execution_state").and_then(JsonValue::as_str) != Some("exited")
                || state["unobserved_settlement_output"] == true
                || state.get("session_id").is_some_and(|id| !id.is_null())
                || state.get("process_exited").and_then(JsonValue::as_bool) != Some(true)
                || !(state.get("exit_code").and_then(JsonValue::as_i64) == Some(0)
                    || (state["search_no_match"] == true && state["exit_code"] == 1)
                    || cancellation_confirmed(state))
                || state.get("error").is_some_and(|error| !error.is_null())
                || state
                    .get("pending_deferred_completions")
                    .is_some_and(|pending| !pending.as_array().is_some_and(Vec::is_empty))
        }) {
            let category = if state["unobserved_settlement_output"] == true {
                "command_output_unobserved"
            } else if state
                .get("pending_deferred_completions")
                .is_some_and(|pending| !pending.as_array().is_some_and(Vec::is_empty))
            {
                "deferred_work_pending"
            } else if state["execution_state"] == "running" || state["session_id"].is_number() {
                "command_running_or_draining"
            } else {
                "command_failed_or_unverified"
            };
            return Err(
                serde_json::json!({"category":category, "session_id":state["session_id"],
                "execution_state":state["execution_state"], "exit_code":state["exit_code"]}),
            );
        }
        let limit = intent
            .limit
            .min(metrics.output_budget.unwrap_or(intent.limit));
        let delivery =
            execute_handler::schema_validated_delivery(response, limit, intent.schema.as_deref());
        let Some(retained) = retained_answers.remove(&turn.sub_id).filter(|_| {
            delivery
                .as_ref()
                .is_err_and(|refusal| refusal["category"] == "empty_output")
        }) else {
            return delivery.map(Some);
        };
        // The retry printed nothing: deliver the answer kept at the refusal,
        // unless new input or a new output schema may have outdated it.
        if retained.schema != intent.schema || retained.input_activity.has_changed().unwrap_or(true)
        {
            return Err(serde_json::json!({"category":"retained_answer_stale",
                "reason":"input or the output schema changed after the refusal; print the answer"}));
        }
        let required_tokens = retained.delivery.text_tokens;
        if required_tokens > limit {
            // A smaller retry budget does not invalidate an otherwise fresh
            // answer. Keep it for another empty retry with an adequate budget.
            retained_answers.insert(turn.sub_id.clone(), retained);
            return Err(serde_json::json!({"category":"output_budget", "limit":limit,
                "required_tokens":required_tokens, "retained_answer":"kept"}));
        }
        Ok(Some(retained.delivery))
    }

    pub(crate) fn cell_parent_call_id(&self, cell_id: &CellId) -> Option<String> {
        let active = self
            .cell_parent_call_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(cell_id.as_str())
            .cloned();
        active.or_else(|| {
            let admission = self
                .packet_admission
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            admission
                .cells
                .get(cell_id.as_str())
                .or_else(|| admission.terminal_cells.get(cell_id.as_str()))
                .and_then(|metrics| metrics.terminal_parent_call_id.clone())
        })
    }

    fn record_delivery_evidence(
        &self,
        cell_id: &CellId,
        tool_name: &ToolName,
        artifact_required: bool,
        artifact: Option<(String, String, u64)>,
        signal: Option<&JsonValue>,
        value: &JsonValue,
    ) -> Option<JsonValue> {
        // Parse and hash before taking the admission guard: a result can be
        // several MiB, and every packet transition in the session waits on it.
        let exact = match (artifact_required, artifact.as_ref()) {
            (true, Some((_, sha256, _))) => {
                let text = value.as_str().or_else(|| value["output"].as_str());
                text.is_some_and(|text| hex::encode(Sha256::digest(text.as_bytes())) == *sha256)
                    || {
                        let parsed =
                            text.and_then(|text| serde_json::from_str::<JsonValue>(text).ok());
                        codex_tools::CanonicalToolResult::json(
                            parsed.as_ref().unwrap_or(value).clone(),
                        )
                        .sha256
                            == *sha256
                    }
            }
            _ => false,
        };
        let mut admission = self
            .packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let metrics = admission.metrics_mut(cell_id.as_str())?;
        // An originating producer obligation is explicitly full coverage.
        // Only the bounded selector branch below records selector-scoped debt.
        let originating_artifact_id = if artifact_required {
            if let Some((id, sha256, bytes)) = artifact {
                let coverage = metrics
                    .delivery_recovery
                    .entry(id.clone())
                    .or_insert_with(|| DeliveryArtifactCoverage {
                        sha256: sha256.clone(),
                        bytes,
                        ranges: Vec::new(),
                        required_ranges: Vec::new(),
                    });
                if coverage.sha256 == sha256 && coverage.bytes == bytes {
                    coverage.required_ranges.clear();
                    if exact {
                        coverage.cover([(0, bytes)]);
                    }
                    Some(id)
                } else {
                    metrics.delivery_blocked = true;
                    None
                }
            } else {
                // Without authenticated identity, a later arbitrary read cannot
                // prove this missing canonical output was recovered.
                metrics.delivery_blocked = true;
                None
            }
        } else {
            None
        };
        if value["complete"] == false
            && let (Some(id), Some(sha256), Some(bytes), Some(results)) = (
                value["artifact_id"].as_str(),
                value["canonical_sha256"].as_str(),
                value["canonical_bytes"].as_u64(),
                value["results"].as_array(),
            )
        {
            let range = |result: &JsonValue| {
                let start = result["canonical_range"]["start"].as_u64()?;
                let end = result["canonical_range"]["end"].as_u64()?;
                (start <= end && end <= bytes).then_some((start, end))
            };
            // A selector error makes the whole read incomplete without hiding
            // the selections that were delivered. Only unfinished results owe
            // recovery; finished ones already delivered their exact ranges.
            let mut required_ranges = Vec::new();
            let mut delivered_ranges = Vec::new();
            let mut unauthenticated = false;
            for result in results {
                match (result["complete"] == true, range(result)) {
                    (true, delivered) => delivered_ranges.extend(delivered),
                    (false, Some((start, end)))
                        if tool_name == &ToolName::plain("read_tool_output")
                            && value["historical_authenticity"] == "unverified"
                            && value["retained_artifact_complete"] == true
                            && result["status"] == "ok"
                            && result["selector"]["kind"] == "bytes"
                            && result["selector"]["start"].as_u64() == Some(start)
                            && result["continuation"]["kind"] == "bytes"
                            && result["continuation"]["start"].as_u64() == Some(end)
                            && result["exact_bytes"].as_u64() == Some(end - start)
                            && (result["text"].is_string() || result["data_base64"].is_string())
                            && let Some(limit) = result["selector"]["end"].as_u64()
                            && end < limit && limit <= bytes
                            && result["continuation"]["end"].as_u64() == Some(limit) =>
                    {
                        // A native command-log page names the delivered prefix,
                        // not the debt, in canonical_range. Owe the full window
                        // and credit only the prefix present in this receipt.
                        required_ranges.push((start, limit));
                        delivered_ranges.push((start, end));
                    }
                    (false, Some(required)) => required_ranges.push(required),
                    (false, None) => unauthenticated = true,
                }
            }
            if unauthenticated {
                // A cursor without authenticated ranges is not proof of exact
                // coverage. Do not make an incomplete search deliverable.
                metrics.delivery_blocked = true;
            } else if !required_ranges.is_empty() {
                let coverage = match metrics.delivery_recovery.entry(id.to_string()) {
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        entry.insert(DeliveryArtifactCoverage {
                            sha256: sha256.to_string(),
                            bytes,
                            ranges: Vec::new(),
                            required_ranges,
                        })
                    }
                    std::collections::hash_map::Entry::Occupied(entry) => {
                        let coverage = entry.into_mut();
                        if coverage.sha256 != sha256 || coverage.bytes != bytes {
                            // Never merge selections from inconsistent coordinate spaces.
                            metrics.delivery_blocked = true;
                        } else if !coverage.required_ranges.is_empty() {
                            coverage.required_ranges.extend(required_ranges);
                        }
                        coverage
                    }
                };
                if coverage.sha256 == sha256 && coverage.bytes == bytes {
                    coverage.cover(delivered_ranges);
                }
            }
        }
        if let Some(evidence) = signal.and_then(|signal| signal.get("semantic_evidence"))
            && evidence["source"] == "artifact"
            && let Some(id) = evidence["scope"].as_str()
            && let Some(coverage) = metrics.delivery_recovery.get_mut(id)
        {
            coverage.observe(evidence);
        }
        // Reuse the scoped missing-range planner after crediting exact bytes.
        // Even a whole-artifact obligation only needs its remaining gaps.
        let recovery = originating_artifact_id.and_then(|id| {
            let coverage = metrics.delivery_recovery.get(&id)?;
            let refusal = delivery_recovery_refusal(std::iter::once((&id, coverage)));
            refusal["recovery"].as_array()?.first().cloned()
        });
        // Keep only unresolved ownership. Exact data and resolved recovery stay
        // in the existing evidence/history owners, not a growing cell ledger.
        metrics
            .delivery_recovery
            .retain(|_, coverage| !coverage.recovered());
        if let Some(evidence) = signal.and_then(|signal| signal.get("semantic_evidence"))
            && evidence["source"] == "artifact"
            && let Some(id) = evidence["scope"].as_str()
        {
            // Authenticated recovery is turn evidence, not a property of the
            // cell that happened to perform the read. Reconcile live siblings
            // under the same owner/lock as closed obligations.
            let turn_id = admission
                .metrics(cell_id.as_str())
                .and_then(|cell| cell.turn_id.clone());
            if let Some(turn_id) = turn_id {
                for cell in admission
                    .cells
                    .values_mut()
                    .filter(|cell| cell.turn_id.as_ref() == Some(&turn_id))
                {
                    if let Some(required) = cell.delivery_recovery.get_mut(id) {
                        required.observe(evidence);
                        if required.recovered() {
                            cell.delivery_recovery.remove(id);
                        }
                    }
                }
                for cell in admission
                    .terminal_cells
                    .values_mut()
                    .filter(|cell| cell.turn_id.as_ref() == Some(&turn_id))
                {
                    if let Some(required) = cell.delivery_recovery.get_mut(id) {
                        required.observe(evidence);
                        if required.recovered() {
                            cell.delivery_recovery.remove(id);
                        }
                    }
                }
            }
            admission.closed_recovery.retain(|_, cells| {
                cells.retain_mut(|coverage| {
                    if let Some(required) = coverage.get_mut(id) {
                        required.observe(evidence);
                        if required.recovered() {
                            coverage.remove(id);
                        }
                    }
                    !coverage.is_empty()
                });
                !cells.is_empty()
            });
        }
        recovery
    }

    pub(crate) fn finish_cell_dispatch(&self, cell_id: &CellId) {
        self.dispatch_broker.close_cell(cell_id);
        // Only registration creates packet state. Accepted child operations
        // keep their own cleanup owner, but cannot recreate a closed packet.
        {
            let mut admission = self
                .packet_admission
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(metrics) = admission.cells.remove(cell_id.as_str()).or_else(|| admission.terminal_cells.remove(cell_id.as_str()))
                && !metrics.delivery_retired
                && !metrics.delivery_recovery.is_empty()
                && let Some(turn_id) = metrics.turn_id
            {
                admission
                    .closed_recovery
                    .entry(turn_id)
                    .or_default()
                    .push(metrics.delivery_recovery);
            }
        }
        self.cell_parent_call_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(cell_id.as_str());
    }


    fn admit_packet_call(
        &self,
        cell_id: &CellId,
        identity_bytes: usize,
    ) -> Result<usize, &'static str> {
        let mut admission = self
            .packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let metrics = admission
            .cells
            .get_mut(cell_id.as_str())
            .ok_or("code mode cell is closed")?;
        // Worst-case JSON escaping of identities plus the bounded preview or
        // artifact descriptor. Reservations include failed calls and pending
        // retention; repeated small results cannot grow an uncharged index.
        let bytes = identity_bytes
            .saturating_mul(6)
            .saturating_add(PACKET_RECOVERY_METADATA_BASE_BYTES);
        let total = metrics.recovery_metadata_bytes.saturating_add(bytes);
        if total > MAX_PACKET_RECOVERY_METADATA_BYTES {
            metrics.delivery_blocked = true;
            return Err(
                "code mode recovery metadata capacity reached; this nested tool did not run. Await started work and use yield_control() to deliver retained receipts before continuing only unexecuted work; do not replay the cell",
            );
        }
        let ordinal = metrics.next_nested_ordinal;
        metrics.next_nested_ordinal = metrics.next_nested_ordinal.saturating_add(1);
        metrics.recovery_metadata_bytes = total;
        metrics.pending_recovery_metadata.insert(ordinal, bytes);
        Ok(ordinal)
    }

    fn try_record_inline_packet_recovery(
        &self,
        cell_id: &CellId,
        ordinal: usize,
        result_bytes: usize,
        recovery: impl FnOnce() -> JsonValue,
    ) -> bool {
        let fits = |metrics: &CodeModePacketMetrics, bytes| {
            bytes <= MAX_INLINE_PACKET_RECOVERY_BYTES.saturating_sub(metrics.inline_recovery_bytes)
        };
        if !self
            .packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .metrics(cell_id.as_str())
            .is_some_and(|metrics| fits(metrics, result_bytes))
        {
            return false;
        }
        // A result can be close to 1 MiB. Construct and charge the complete
        // candidate without holding the shared admission mutex.
        let recovery = recovery();
        let mut counter = BoundedJsonWriter::new(0);
        if serde_json::to_writer(&mut counter, &recovery).is_err() {
            return false;
        }
        let mut admission = self
            .packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(metrics) = admission.metrics_mut(cell_id.as_str()) else {
            return false;
        };
        // A sibling can consume the space while the candidate is built.
        if !fits(metrics, counter.total_bytes) {
            return false;
        }
        metrics.inline_recovery_bytes += counter.total_bytes;
        metrics.nested_recovery.insert(ordinal, recovery);
        true
    }

    fn queue_packet_retention(
        &self,
        session: &Session,
        cell_id: &CellId,
        passive: bool,
        retention: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> (Option<PacketRetentionTail>, PacketRetentionTail) {
        let (done, receiver) = tokio::sync::oneshot::channel();
        let tail = async move {
            let _ = receiver.await;
        }
        .boxed()
        .shared();
        let mut admission = self
            .packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut reservation = None;
        let mut saturated = false;
        let previous = admission.metrics_mut(cell_id.as_str()).and_then(|metrics| {
            if passive {
                let pending = Arc::clone(metrics.archive_pending.get_or_insert_with(Default::default));
                // Bound accepted work per cell; excess is bounded by the
                // runtime's outstanding callbacks. The permit also bounds
                // outstanding archives from cells that have already ended.
                saturated = pending.fetch_add(1, Ordering::Relaxed) >= 4;
                reservation = Some(PacketArchiveReservation {
                    pending,
                    _cell_permit: metrics.receipt_permit.clone(),
                });
                metrics.archive_tail.replace(tail.clone())
            } else {
                metrics.retention_tail.replace(tail.clone())
            }
        });
        drop(admission);
        let backpressure = if !passive || saturated { previous.clone() } else { None };
        // Accepted work belongs to the session, not its observer. Passive
        // archival is ordered independently of required packet durability.
        session.terminal_tasks.spawn(async move {
            if let Some(previous) = previous {
                previous.await;
            }
            retention.await;
            drop(reservation);
            let _ = done.send(());
        });
        (backpressure, tail)
    }

    async fn flush_packet_retention(&self, cell_id: &CellId) {
        // Snapshot without removing the tail: cancellation of a wait must not
        // break ordering, and a live cell may enqueue more work during a yield.
        let tail = self
            .packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .metrics(cell_id.as_str())
            .and_then(|metrics| metrics.retention_tail.clone());
        if let Some(tail) = tail {
            tail.await;
        }
    }

    async fn observe_packet_retention(
        &self,
        cell_id: &CellId,
        terminating: bool,
        cancellation: &tokio_util::sync::CancellationToken,
    ) -> bool {
        let flush = self.flush_packet_retention(cell_id);
        tokio::pin!(flush);
        tokio::select! {
            biased;
            _ = &mut flush => true,
            _ = cancellation.cancelled() => false,
            _ = async {
                if terminating { tokio::time::sleep(std::time::Duration::from_millis(100)).await; }
                else { std::future::pending::<()>().await; }
            } => false,
        }
    }

    fn record_packet_recovery(&self, cell_id: &CellId, ordinal: usize, recovery: JsonValue) -> bool {
        let mut admission = self.packet_admission.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(metrics) = admission.metrics_mut(cell_id.as_str()) {
            metrics.nested_recovery.insert(ordinal, recovery);
            return true;
        }
        false
    }

    fn complete_packet_call(
        &self,
        cell_id: &CellId,
        ordinal: usize,
        settled_without_effects: bool,
        post_tool_use_feedback: Vec<FunctionCallOutputContentItem>,
        nested_result: Option<CodeModeNestedResultEvidence>,
        required_terminal: Option<(RequiredToolTerminalCause, String)>,
    ) {
        let mut admission = self
            .packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(metrics) = admission.metrics_mut(cell_id.as_str()) else {
            return;
        };
        if let Some(reserved) = metrics.pending_recovery_metadata.remove(&ordinal)
            && metrics.nested_recovery.get(&ordinal).is_some_and(|recovery| {
                recovery["outcome"].get("result").is_some()
            })
        {
            // The complete inline envelope is already charged to the separate
            // aggregate inline budget. Its settled call no longer needs a
            // worst-case artifact-descriptor reservation as well. Keep pending
            // storage and non-inline recovery reservations unchanged.
            metrics.recovery_metadata_bytes =
                metrics.recovery_metadata_bytes.saturating_sub(reserved);
        }
        if let Some(pending) = metrics.pending_call_identities.remove(&ordinal) {
            if settled_without_effects {
                metrics.settled_no_effect_calls += 1;
            }
            let mut entry = pending.identity;
            entry["execution"] = pending.dispatch.execution_observation();
            if settled_without_effects {
                entry["effects"] = "none".into();
            }
            if entry["execution"]["state"] == "queued" {
                // This packet owner rejected the call before dispatch. It
                // cannot claim the dispatch owner admitted or ran anything.
                entry["execution"] = serde_json::json!({
                    "state": "terminal", "terminal_outcome": "rejected_before_dispatch",
                    "handler_started": false,
                });
            }
            // An ordinary settled result is already the terminal receipt.
            // Close a previously reported live state once, without echoing
            // every successful nested result into a second notification.
            if pending.last_observation.is_some()
                || entry["execution"]["terminal_outcome"] != "completed"
            {
                metrics.settled_call_transitions.push(entry);
            }
        }
        metrics.delivery_blocked |= required_terminal.is_some() || !post_tool_use_feedback.is_empty();
        if let Some(result) = &nested_result {
            match result.delivery_observation {
                Some(DeliveryObservation::CancelledPassiveWait(handle)) if result.failed => {
                    // Bound debt across repeated yields and fail closed on overflow.
                    if metrics.pending_delivery_observations.len() < MAX_LISTED_UNSETTLED_NESTED_CALLS {
                        metrics.pending_delivery_observations.insert(handle);
                    } else if !metrics.pending_delivery_observations.contains(&handle) {
                        metrics.delivery_blocked = true;
                    }
                }
                Some(DeliveryObservation::CollectedTerminalStreams(handle)) if !result.failed => {
                    metrics.pending_delivery_observations.remove(&handle);
                }
                _ => metrics.delivery_blocked |= result.failed,
            }
        }
        metrics
            .post_tool_use_feedback
            .extend(post_tool_use_feedback);
        if let Some(nested_result) = nested_result {
            metrics.nested_recovery.entry(ordinal).or_insert_with(|| {
                serde_json::json!({
                    "call_id": nested_result.call_id, "tool_name": nested_result.tool_name,
                    "failed": nested_result.failed, "output": nested_result.output,
                    "output_truncated": nested_result.output_truncated,
                    "recovery_available": !nested_result.output_truncated,
                })
            });
            if let Some(state) = &nested_result.command_state {
                let session = command_state_session(state);
                if let Some(session) = session {
                    metrics
                        .command_states
                        .retain(|previous| command_state_session(previous) != Some(session));
                }
                metrics.command_states.push(state.clone());
            }
            if metrics.nested_results.len() == MAX_RETAINED_NESTED_RESULTS {
                metrics.omitted_nested_result_count =
                    metrics.omitted_nested_result_count.saturating_add(1);
            }
            if metrics.nested_results.len() < MAX_RETAINED_NESTED_RESULTS {
                metrics.nested_results.push(nested_result);
            } else if let Some((latest_index, latest)) = metrics
                .nested_results
                .iter()
                .enumerate()
                .max_by_key(|(_, result)| (!result.failed, result.ordinal))
                && (!nested_result.failed, nested_result.ordinal) < (!latest.failed, latest.ordinal)
            {
                metrics.nested_results[latest_index] = nested_result;
            }
        }
        if let Some((cause, message)) = required_terminal {
            let candidate = CodeModeNestedTerminal {
                ordinal,
                cause,
                message,
            };
            if metrics
                .first_required_terminal
                .as_ref()
                .is_none_or(|current| candidate.ordinal < current.ordinal)
            {
                metrics.first_required_terminal = Some(candidate);
            }
        }
    }


    fn finish_packet(&self, cell_id: &str, retain_terminal: bool) -> CodeModePacketReceipt {
        let mut admission = self
            .packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        admission.restore_terminal(cell_id);
        // Piggyback meaningful transitions on an already-requested packet.
        // No polling task, notification, model wakeup, or guessed queue rank.
        let mut unsettled_nested_calls = Vec::new();
        let mut nested_call_transitions = Vec::new();
        if let Some(metrics) = admission.cells.get_mut(cell_id) {
            for pending in metrics.pending_call_identities.values_mut() {
                let observation = pending.dispatch.execution_observation();
                let mut entry = pending.identity.clone();
                entry["execution"] = observation.clone();
                if pending.native_read_without_hooks {
                    entry["effects"] = "none".into();
                }
                if pending.last_observation.as_ref() != Some(&observation) {
                    nested_call_transitions.push(entry.clone());
                    pending.last_observation = Some(observation);
                }
                unsettled_nested_calls.push(entry);
            }
        }
        let mut metrics = admission
            .cells
            .get_mut(cell_id)
            .map(|metrics| {
                let next_nested_ordinal = metrics.next_nested_ordinal;
                let mut packet = std::mem::take(metrics);
                metrics.receipt_permit = packet.receipt_permit.take();
                metrics.terminal_parent_call_id = packet.terminal_parent_call_id.take();
                // A steered observer may leave storage or native callbacks
                // pending. Keep their reservations until an observed drain;
                // a slow disk must not let a new packet over-admit effects.
                metrics.recovery_metadata_bytes = if packet
                    .retention_tail
                    .as_ref()
                    .is_some_and(|tail| tail.peek().is_none())
                {
                    packet.recovery_metadata_bytes
                } else {
                    packet.pending_recovery_metadata.values().sum()
                };
                metrics.pending_recovery_metadata =
                    std::mem::take(&mut packet.pending_recovery_metadata);
                // Unsettled calls stay named until they settle; the receipt
                // keeps a snapshot for a terminal response to report.
                metrics.pending_call_identities = packet.pending_call_identities.clone();
                metrics.retention_tail = packet.retention_tail.take();
                metrics.archive_tail = packet.archive_tail.take();
                metrics.archive_pending = packet.archive_pending.take();
                // Live output and steering can cross outstanding child calls.
                // Drain response data, but keep registration order for the cell.
                metrics.next_nested_ordinal = next_nested_ordinal;
                metrics.settled_no_effect_calls = packet.settled_no_effect_calls;
                metrics.output_budget = packet.output_budget;
                metrics.output_budget_explicit = packet.output_budget_explicit;
                metrics.turn_id = packet.turn_id.take();
                metrics.delivery_retired = packet.delivery_retired;
                metrics.delivery_intent = packet.delivery_intent.take();
                metrics.delivery_blocked = packet.delivery_blocked;
                metrics.pending_delivery_observations =
                    std::mem::take(&mut packet.pending_delivery_observations);
                metrics.delivery_recovery = std::mem::take(&mut packet.delivery_recovery);
                if metrics.delivery_intent.is_some() {
                    metrics.command_states = packet.command_states.clone();
                }
                if retain_terminal {
                    metrics.first_required_terminal = packet.first_required_terminal.clone();
                }
                packet
            })
            .unwrap_or_default();
        metrics
            .nested_results
            .sort_unstable_by_key(|result| result.ordinal);
        nested_call_transitions.append(&mut metrics.settled_call_transitions);
        CodeModePacketReceipt {
            command_states: metrics.command_states,
            post_tool_use_feedback: metrics.post_tool_use_feedback,
            nested_results: metrics.nested_results,
            nested_recovery: metrics.nested_recovery,
            omitted_nested_result_count: metrics.omitted_nested_result_count,
            first_required_terminal: metrics.first_required_terminal,
            tool_output_recovery_count: metrics.tool_output_recovery_count,
            output_budget: metrics.output_budget,
            output_budget_explicit: metrics.output_budget_explicit,
            unsettled_nested_calls,
            nested_call_transitions,
            unobserved_settlements: metrics.unobserved_settlements,
            omitted_unobserved_settlement_count: metrics.omitted_unobserved_settlement_count,
            nested_calls_admitted: metrics.next_nested_ordinal,
            settled_no_effect_calls: metrics.settled_no_effect_calls,
        }
    }

    pub(crate) fn record_owner_drained_continuation(
        &self,
        cell_id: &CellId,
        continuation: crate::session::turn_execution::PendingOwnerDrainedContinuation,
    ) {
        self.dispatch_broker
            .record_continuation(cell_id, continuation);
    }

    pub(crate) fn owner_drained_continuation_snapshot(
        &self,
        owner_key: &str,
    ) -> Vec<crate::session::turn_execution::PendingOwnerDrainedContinuation> {
        self.dispatch_broker
            .continuation_snapshot(&CellId::new(owner_key.to_string()))
    }

    pub(crate) fn acknowledge_owner_drained_continuations(
        &self,
        owner_key: &str,
        accepted: &[codex_protocol::protocol::TurnTimingDeterministicContinuationReceipt],
    ) {
        self.dispatch_broker
            .acknowledge_continuations(&CellId::new(owner_key.to_string()), accepted);
    }

    pub(crate) fn start_turn_worker(
        &self,
        session: &Arc<Session>,
        step_context: Arc<StepContext>,
        tracker: SharedTurnDiffTracker,
        request_signals: crate::session::turn_execution::SamplingRequestSignalCollector,
    ) -> Option<CodeModeDispatchWorker> {
        self.seal_completed_cells();
        let turn = &step_context.turn;
        let tool_mode = effective_tool_mode(turn);
        if !matches!(tool_mode, ToolMode::CodeMode | ToolMode::CodeModeOnly) {
            return None;
        }

        let exec = ExecContext {
            session: Arc::clone(session),
            turn: Arc::clone(turn),
        };
        Some(
            self.dispatch_broker
                .start_turn_worker(exec, step_context, tracker, request_signals),
        )
    }

    async fn session(&self) -> Result<Arc<dyn CodeModeSession>, String> {
        if self.shutting_down.load(Ordering::Acquire) {
            return Err("code mode session is shutting down".to_string());
        }
        let session = self
            .session
            .get_or_try_init(|| async {
                if self.shutting_down.load(Ordering::Acquire) {
                    return Err("code mode session is shutting down".to_string());
                }
                // Publish successful creation even if shutdown races it. The shutdown
                // waiter owns cleanup and must receive any error from that cleanup.
                self.session_provider
                    .create_session(self.dispatch_broker.clone())
                    .await
            })
            .await?;
        if self.shutting_down.load(Ordering::Acquire) {
            return Err("code mode session is shutting down".to_string());
        }
        Ok(Arc::clone(session))
    }
}

fn refresh_ready_command_states(exec: &ExecContext, packet: &mut CodeModePacketReceipt) {
    use codex_tools::ToolOutput;
    let hook_name = crate::tools::hook_names::HookToolName::exec_command();
    if !exec.session.hooks()
        .plan_post_tool_use(hook_name.name(), hook_name.matcher_aliases())
        .is_empty()
    {
        // A first terminal observation must run the original command's hook
        // through write_stdin's lifecycle. Ready-only projection cannot own it.
        return;
    }
    for state in &mut packet.command_states {
        let Some(process_id) = state["session_id"].as_u64().and_then(|id| u32::try_from(id).ok()) else { continue; };
        let Some(incarnation) = state.pointer("/session_capabilities/incarnation")
            .and_then(JsonValue::as_str).and_then(|id| uuid::Uuid::parse_str(id).ok()) else { continue; };
        let Some(result) = exec.session.services.unified_exec_manager.try_finish_for_packet(
            process_id, incarnation, exec.turn.model_info.truncation_policy.into(),
            Some(codex_code_mode::MAX_NESTED_COMMAND_OUTPUT_TOKENS),
        ) else { continue; };
        let result = result.code_mode_result(&ToolPayload::Function { arguments: "{}".into() });
        let Some(mut refreshed) = command_result_state(&result) else { continue; };
        // Completion proof may be fresh even though the script saw only a live
        // handle. New output still needs model attention before direct delivery.
        if result["output"].as_str().is_some_and(|output| !output.is_empty())
            || result["output_reduced"] == true
        {
            refreshed["unobserved_settlement_output"] = true.into();
        }
        for key in ["call_id", "tool", "polled_session_id", "pending_deferred_completions"] {
            if let Some(value) = state.get(key) { refreshed[key] = value.clone(); }
        }
        // Ready-only settlement has no handler preflight context of its own.
        if refreshed.get("repair").is_none()
            && let Some(repair) = state.get("repair")
        {
            refreshed["repair"] = repair.clone();
        }
        packet.post_tool_use_feedback.push(FunctionCallOutputContentItem::InputText {
            text: serde_json::json!({"nested_command_settlement": {
                "call_id": state["call_id"], "result": result,
                "notice": "This ready-only owner settlement supersedes the earlier command snapshot; no command was rerun.",
            }}).to_string(),
        });
        *state = refreshed;
    }
}

/// Packaged exec output, the nested call ids it delivered, and the delivery
/// decision consumed by `attach_delivery_decision`.
type RuntimeResponseOutput = (
    FunctionToolOutput,
    Vec<String>,
    Result<Option<execute_handler::ValidatedDelivery>, JsonValue>,
);

async fn handle_runtime_response(
    exec: &ExecContext,
    response: RuntimeResponse,
    max_output_tokens: Option<usize>,
    context_token_limit: usize,
    started_at: std::time::Instant,
) -> Result<RuntimeResponseOutput, String> {
    // Nested tool results have already crossed their owning tool boundary. Keep
    // one coherent, model-safe exec packet here instead of applying the much
    // smaller generic per-tool diagnostic budget a second time.
    let hard_limit = exec
        .turn
        .config
        .tool_output_token_limit
        .unwrap_or(codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL)
        .min(codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL)
        .min(context_token_limit);
    let original_image_detail_supported = can_request_original_image_detail(&exec.turn.model_info);

    let cell_id = runtime_response_cell_id(&response);
    let mut packet = exec.session.services.code_mode_service.finish_packet(
        cell_id,
        !runtime_response_is_terminal(&response),
    );
    // Recovery contains every settled result, including results omitted from
    // bounded inline diagnostics. Pending retention descriptors can also be
    // present, so exclude the packet's exact unsettled-call snapshot.
    let delivered_call_ids = {
        let unsettled = packet
            .unsettled_nested_calls
            .iter()
            .filter_map(|entry| entry["call_id"].as_str())
            .collect::<std::collections::HashSet<_>>();
        packet
            .nested_recovery
            .values()
            .filter_map(|entry| entry["call_id"].as_str())
            .filter(|call_id| !unsettled.contains(call_id))
            // A cancelled callback can be dropped before it creates a result.
            // The packet still carries the dispatch owner's terminal abort
            // receipt. Persist that cancellation, not a fabricated tool result.
            .chain(packet.nested_call_transitions.iter().filter_map(|entry| {
                (entry["execution"]["state"] == "terminal"
                    && matches!(
                        entry["execution"]["terminal_outcome"].as_str(),
                        Some("aborted_before_admission" | "aborted_after_admission")
                    ))
                .then(|| entry["call_id"].as_str())
                .flatten()
            }))
            .map(str::to_owned)
            .collect()
    };
    refresh_ready_command_states(exec, &mut packet);
    // Ready-only settlement stays outside the packet-admission lock. Eligibility
    // consumes the owner's refreshed proof, never a guessed process-exit flag.
    let delivery = exec.session.services.code_mode_service.delivery_for_response(
        &CellId::new(cell_id.to_string()),
        &exec.turn,
        &response,
        &packet.command_states,
    );
    tracing::info!(
        target: "codex.code_mode.packet",
        cell_id,
        post_tool_use_feedback_count = packet.post_tool_use_feedback.len(),
        retained_nested_result_count = packet.nested_results.len(),
        omitted_nested_result_count = packet.omitted_nested_result_count,
        "code-mode packet admission receipt"
    );
    let quiet_code_mode_result = matches!(&response, RuntimeResponse::Result {
        content_items, error_text: None, output_loss: None, ..
    } if content_items.is_empty())
        && packet.post_tool_use_feedback.is_empty()
        && packet.unsettled_nested_calls.is_empty()
        && packet.command_states.is_empty();
    let mut post_tool_use_feedback = packet.post_tool_use_feedback;
    if !packet.nested_call_transitions.is_empty() {
        let notice = if runtime_response_is_terminal(&response)
            && packet.nested_call_transitions.iter().all(|entry| entry["effects"] == "none")
        {
            "These invocations had no external effects. Reuse retained results and address only work still needed."
        } else {
            match &response {
                RuntimeResponse::Yielded { .. } | RuntimeResponse::ExplicitYield { .. } => {
                    "Invocation state from the dispatch owner; terminal does not prove child-process exit or rollback. Resume this cell through its existing handle; do not relaunch its work."
                }
                RuntimeResponse::Result { .. } | RuntimeResponse::Terminated { .. } => {
                    "Invocation state from the dispatch owner; terminal does not prove child-process exit or rollback. The cell has ended. Inspect retained results and independently issued live handles; do not resume or replay the cell."
                }
            }
        };
        post_tool_use_feedback.push(FunctionCallOutputContentItem::InputText {
            text: serde_json::json!({"nested_call_transitions": packet.nested_call_transitions,
                "notice": notice}).to_string(),
        });
    }
    let pending_effects_possible = packet.unsettled_nested_calls.iter().any(|entry| entry["effects"] != "none");
    let cancelled_nested_calls = matches!(&response, RuntimeResponse::Terminated { .. }).then(|| {
        let mut calls = packet.nested_recovery.values().map(|entry| {
            // Reuse the existing exact-artifact index instead of placing a
            // second full successful read into non-spillable native metadata.
            let mut entry = compact_emitted_packet_recovery(entry.clone(), "");
            let failed = entry["failed"].as_bool().or_else(|| packet.nested_results.iter()
                .find(|result| Some(result.call_id.as_str()) == entry["call_id"].as_str())
                .map(|result| result.failed));
            let aborted = entry.pointer("/outcome/result/status").and_then(JsonValue::as_str) == Some("aborted");
            entry["disposition"] = match failed.filter(|_| !aborted) {
                Some(false) => "settled_success", Some(true) => "settled_failure", None => "unresolved",
            }.into();
            entry
        }).collect::<Vec<_>>();
        calls.extend(packet.unsettled_nested_calls.iter().map(|entry| {
            let mut entry = entry.clone();
            entry["disposition"] = "unresolved".into();
            entry
        }));
        serde_json::json!({"calls":calls,"retry_safe":false})
    });
    let needs_retained_results = response_needs_retained_nested_results(&response);
    let mut nested_presentations = std::collections::BTreeMap::new();
    let mut nested_recovery_preview = None;
    let mut preserve_emitted_prefix_offsets = false;
    let nested_results = if needs_retained_results {
        let content_items = match &response {
            RuntimeResponse::Result { content_items, .. }
            | RuntimeResponse::Terminated { content_items, .. }
            | RuntimeResponse::Yielded { content_items, .. }
            | RuntimeResponse::ExplicitYield { content_items, .. } => content_items,
        };
        let emitted_items = into_function_call_output_content_items(content_items.clone());
        let emitted_text = emitted_items.iter().filter_map(|item| match item {
            FunctionCallOutputContentItem::InputText { text } => Some(text.as_str()),
            _ => None,
        }).collect::<Vec<_>>();
        for (ordinal, entry) in &mut packet.nested_recovery {
            if let Some(presentation) = compact_emitted_native_read(entry, &emitted_text) {
                let (text, truncated, _) = bounded_serialized_json(&presentation);
                nested_presentations.insert(*ordinal, (text, truncated));
                entry["outcome"]["result"] = presentation;
            }
        }
        if packet.omitted_nested_result_count > 0
            || packet
                .nested_results
                .iter()
                .any(|result| result.output_truncated)
        {
            let emitted = match &response {
                RuntimeResponse::Result { content_items, .. }
                | RuntimeResponse::Terminated { content_items, .. }
                | RuntimeResponse::Yielded { content_items, .. }
                | RuntimeResponse::ExplicitYield { content_items, .. } => code_mode_text_content(
                    &into_function_call_output_content_items(content_items.clone()),
                ),
            };
            let script_failed = matches!(
                &response,
                RuntimeResponse::Result {
                    error_text: Some(_),
                    ..
                }
            );
            let mut directory = Vec::with_capacity(packet.nested_recovery.len());
            for (ordinal, entry) in packet.nested_recovery {
                // A retained structured selection already has an exact recovery
                // recipe. Keep its source identity, not a truncated graph preview.
                let structured_summary = if script_failed
                    && entry["failed"] == false
                    && entry["tool_name"] == "read_file"
                    && let Some(result) = entry.pointer("/outcome/result")
                    && result["retained_artifact_complete"] == true
                    && is_complete_structured_read(result)
                {
                    Some(serde_json::json!({
                        "path": result["path"],
                        "environment_id": result["environment_id"],
                        "source_sha256": result["source_sha256"],
                        "complete": result["complete"],
                        "file_complete": result["file_complete"],
                    }))
                } else {
                    None
                };
                let mut entry = compact_emitted_packet_recovery(entry, &emitted);
                // Preserve the existing inline references for bytes already
                // printed by the script. Spill only an unprojected result.
                if let Some(result) = entry.pointer("/outcome/result") {
                    let has_emitted_prefix = ["stdout", "stderr", "output"]
                        .iter()
                        .any(|key| result[*key].get("emitted_prefix").is_some());
                    preserve_emitted_prefix_offsets |= has_emitted_prefix;
                    if script_failed && !has_emitted_prefix {
                        retain_bulk_failed_cell_result(exec, &mut entry).await;
                    }
                }
                if script_failed
                    && entry["failed"] == false
                    && entry["outcome"]["recovery"]["tool"] == "read_tool_output"
                    && entry["outcome"]["recovery"]["arguments"]["artifact_id"]
                        == entry["outcome"]["artifact_id"]
                    && entry["outcome"]["artifact_id"].is_string()
                {
                    if let Some(summary) = structured_summary {
                        entry["outcome"]["summary"] = summary;
                    }
                    if entry["outcome"]["summary"].is_object() {
                        nested_presentations.entry(ordinal).or_insert_with(|| (
                            serde_json::json!({"see":"nested_result_recovery_directory: matching call_id, outcome.summary and outcome.recovery"}).to_string(),
                            true,
                        ));
                    }
                }
                // Don't print a truncated success preview or a settled raw
                // read twice. The inline result must reproduce the preview
                // for this exact call; a locator alone is not equivalent.
                if let Some(preview) = packet.nested_results.iter().find(|r| r.ordinal == ordinal)
                    && !preview.failed
                    && entry["call_id"].as_str() == Some(preview.call_id.as_str())
                    && entry["tool_name"].as_str() == Some(preview.tool_name.as_str())
                    && entry["failed"] == false
                    && let Some(full) = entry.pointer("/outcome/result")
                    && (preview.output_truncated
                        || (script_failed && preview.tool_name == "read_file"
                            && full["read_mode"] == "byte_ranges"))
                    && (!matches!(preview.tool_name.as_str(), "read_file" | "read_tool_output")
                        || full["complete"] == true)
                    && !nested_presentations.contains_key(&ordinal)
                    && bounded_serialized_json(full).0 == preview.output
                {
                    nested_presentations.insert(ordinal, (
                        serde_json::json!({"see":"nested_result_recovery_directory: matching call_id, outcome.result"}).to_string(),
                        true,
                    ));
                }
                directory.push(entry);
            }
            let mut directory = serde_json::json!({
                "nested_result_recovery_directory": directory,
                "omitted_inline_result_count": packet.omitted_nested_result_count,
                "notice": "Inline diagnostics retain at most two results. Recover settled outcomes through this directory; do not rerun successful siblings. Artifact bytes are historical evidence, not fresh execution.",
            });
            let canonical_text = directory.to_string();
            let mut compacted = false;
            if let Some(entries) = directory["nested_result_recovery_directory"].as_array_mut() {
                for entry in entries {
                    let compacted_escaped = compact_escaped_command_display(entry, &emitted);
                    preserve_emitted_prefix_offsets |= compacted_escaped;
                    compacted |= compacted_escaped;
                    compacted |= compact_exact_failed_command_streams(entry);
                }
            }
            if compacted {
                nested_recovery_preview =
                    Some((post_tool_use_feedback.len(), directory.to_string()));
            }
            post_tool_use_feedback.push(FunctionCallOutputContentItem::InputText {
                text: canonical_text,
            });
        }
        packet.nested_results
    } else {
        Vec::new()
    };
    // The script handled what it observed. A cancelled wait observed only an
    // error, so the owner's settled outcome must still reach the model. Cells
    // that keep retained results already carry it in those results.
    if !needs_retained_results {
        post_tool_use_feedback.extend(packet.unobserved_settlements);
        if packet.omitted_unobserved_settlement_count > 0 {
            post_tool_use_feedback.push(FunctionCallOutputContentItem::InputText {
                text: serde_json::json!({
                    "omitted_unobserved_nested_settlements": packet.omitted_unobserved_settlement_count,
                    "retry_safe": false,
                })
                .to_string(),
            });
        }
    }
    // A finished script is not the outcome of nested calls it stopped waiting
    // for. Name them so the model inspects their effects instead of replaying.
    if !matches!(
        &response,
        RuntimeResponse::Yielded { .. } | RuntimeResponse::ExplicitYield { .. }
    ) && !packet.unsettled_nested_calls.is_empty()
    {
        post_tool_use_feedback.push(FunctionCallOutputContentItem::InputText {
            text: serde_json::json!({"unsettled_nested_calls": {
                "count": packet.unsettled_nested_calls.len(),
                "calls": packet
                    .unsettled_nested_calls
                    .iter()
                    .take(MAX_LISTED_UNSETTLED_NESTED_CALLS)
                    .collect::<Vec<_>>(),
                "retry_safe": false,
                "notice": if pending_effects_possible {
                    "Some nested calls had not settled when the cell ended and may have effects. Inspect current state for calls not marked effects:none before retrying, and do not replay the cell."
                } else {
                    "These read-only calls had not returned when the cell ended. They had no external effects; reissue only reads still needed."
                },
            }})
            .to_string(),
        });
    }
    // Host lifecycle state stays in the canonical record. Only live handles
    // need a separate inline receipt when the script did not print them.
    let canonical_states = packet.command_states;
    let completed_cleanly = matches!(
        &response,
        RuntimeResponse::Result {
            error_text: None,
            output_loss: None,
            ..
        }
    );
    for state in &canonical_states {
        // A script printing only result.output must not hide a crashed or
        // unstarted command behind later successful output.
        if (state["exit_code"].as_i64().is_some_and(|code| code != 0)
            && !(state["search_no_match"] == true && state["exit_code"] == 1)
            && !cancellation_confirmed(state))
            || state["execution_state"] == "unknown"
            || state["execution_state"] == "not_started"
            || state.get("error").is_some_and(|error| !error.is_null())
        {
            post_tool_use_feedback.push(FunctionCallOutputContentItem::InputText {
                text: serde_json::json!({"nested_command_failure": {
                    "call_id": state["call_id"],
                    "exit_code": state["exit_code"],
                    "execution_state": state["execution_state"],
                    "process_exited": state["process_exited"],
                    "error": state.get("error").and_then(JsonValue::as_str).map(|error| {
                        codex_utils_string::truncate_middle_chars(error, 1_024)
                    }),
                }})
                .to_string(),
            });
        }
    }
    // A `cell_recovery` read may have raised the cell's recorded budget.
    let requested = max_output_tokens
        .unwrap_or(codex_code_mode::DEFAULT_MAX_OUTPUT_TOKENS_PER_EXEC_CALL)
        .max(packet.output_budget.unwrap_or_default())
        .min(hard_limit);
    let completed_cell_id = cell_id.to_string();
    let mut output = format_runtime_response(
        response,
        requested,
        hard_limit,
        original_image_detail_supported,
        started_at,
        post_tool_use_feedback,
        nested_results,
        nested_presentations,
        nested_recovery_preview,
        preserve_emitted_prefix_offsets,
        packet.first_required_terminal,
        (packet.tool_output_recovery_count > 0 && !packet.output_budget_explicit)
            .then_some(hard_limit),
        &canonical_states,
        completed_cleanly,
        packet.nested_calls_admitted == 0,
        !pending_effects_possible && canonical_states.is_empty()
            && packet.settled_no_effect_calls + packet.unsettled_nested_calls.len() == packet.nested_calls_admitted,
    );
    if quiet_code_mode_result {
        output = merge_code_mode_signal(output, serde_json::json!({"quiet_code_mode_result": true}));
    }
    // The cell budget is the only projection in-cell recovery crosses after
    // its own bounded read, so a truncated delivery reduced that evidence again.
    if packet.tool_output_recovery_count > 0
        && output.essential_inline.get(VISIBLE_OUTPUT_TRUNCATED_KEY) == Some(&JsonValue::Bool(true))
    {
        exec.turn
            .turn_timing_state
            .record_tool_output_recovery_retruncation();
    }
    if completed_cleanly && !needs_retained_results {
        // The script consumed its recovery results and emitted its own result.
        // Keep drain accounting without appending raw recovered pages to that
        // computed answer. Failed, silent, and yielded cells retain the fallback.
        let service = &exec.session.services.code_mode_service;
        let receipts = service
            .owner_drained_continuation_snapshot(&completed_cell_id)
            .into_iter()
            .map(|continuation| continuation.receipt)
            .collect::<Vec<_>>();
        output.deterministic_continuation_receipts.extend(receipts);
    }
    output.essential_inline.insert(
        "nested_commands".into(),
        JsonValue::Array(canonical_states.clone()),
    );
    if !canonical_states.is_empty()
        && let Some(canonical) = &mut output.canonical_body
    {
        canonical.push(FunctionCallOutputContentItem::InputText {
            text: serde_json::json!({"nested_commands": canonical_states}).to_string(),
        });
    }
    if let Some(calls) = cancelled_nested_calls {
        output.essential_inline.insert("cancelled_nested_calls".into(), calls);
    }
    Ok((output, delivered_call_ids, delivery))
}

/// Host observation is not a rollback. Route failure through packet formatting
/// so known effects and outstanding call identities survive observer cleanup.
fn observation_error_response(cell_id: &CellId, error: String) -> RuntimeResponse {
    RuntimeResponse::Result {
        cell_id: cell_id.clone(),
        content_items: Vec::new(),
        error_text: Some(format!("Host observation failed: {error}. The enclosing cell state is uncertain; completed nested effects were not rolled back. Do not replay the cell.")),
        output_loss: None,
    }
}

fn observation_failed(response: &RuntimeResponse) -> bool {
    matches!(response, RuntimeResponse::Result{error_text:Some(error),..} if error.starts_with("Host observation failed:"))
}

fn runtime_response_is_terminal(response: &RuntimeResponse) -> bool {
    matches!(
        response,
        RuntimeResponse::Terminated { .. } | RuntimeResponse::Result { .. }
    ) && !observation_failed(response)
}

fn command_control_receipts(
    states: &[JsonValue],
    visible: &str,
    completed_cleanly: bool,
) -> Vec<FunctionCallOutputContentItem> {
    let mut items = Vec::new();
    // A zero text budget must not erase the only handle for still-owned work.
    for state in states {
        // A terminal process may still own an undrained pipe. Its handle is
        // actionable until the command owner removes it, even after exit.
        if command_owns_work(state) && !shows_session_handle(visible, state) {
            items.push(FunctionCallOutputContentItem::InputText {
                text: format!("Running command session_id: {}", state["session_id"]),
            });
            if state["session_capabilities"].is_object() {
                items.push(FunctionCallOutputContentItem::InputText {
                    text: serde_json::json!({
                        "session_id": state["session_id"],
                        "session_capabilities": state["session_capabilities"],
                        "continuation": state["continuation"],
                    })
                    .to_string(),
                });
            }
        }
        // A failed stage can have owner advice even when a later shell stage
        // made the script exit zero. Preserve it without reclassifying the exit.
        if let Some(repair) = state["repair"].as_str().filter(|repair| {
            !visible_json_contains(visible, |value| value["repair"].as_str() == Some(*repair))
        }) {
            items.push(FunctionCallOutputContentItem::InputText {
                text: serde_json::json!({
                    "nested_command_diagnostic": true,
                    "call_id": state["call_id"],
                    "repair": repair,
                }).to_string(),
            });
        }
        // Printing only result.output must not discard the recovery route for
        // bytes omitted by the nested command, even if the outer packet fits.
        if state["output_reduced"] == true
            && !(completed_cleanly && state["display_suppressed"] == true)
        {
            let mut receipt = serde_json::json!({
                "nested_command_display_reduced": true,
                "call_id": state["call_id"],
                "cumulative_streams_complete": state["streams_complete"],
            });
            if let Some(artifact_id) = state["raw_output_artifact_id"].as_str() {
                // A shown route does not show that its log stopped at the ceiling.
                if shows_command_recovery(visible, state)
                    && state["raw_output_artifact_retention_limit_reason"] != "per_command_log_ceiling"
                {
                    continue;
                }
                receipt["artifact_id"] = artifact_id.into();
                receipt["recovery_tool"] = "read_tool_output".into();
            } else {
                // Do not offer a nonexistent locator or silently imply that
                // omitted bytes can be recovered by another tool call.
                receipt["recovery_available"] = false.into();
            }
            if let Some(error) = state["raw_output_artifact_error"].as_str() {
                receipt["raw_output_artifact_error"] =
                    codex_utils_string::truncate_middle_chars(error, 256).into();
            }
            // The command owner already knows the omitted range. Preserve its
            // executable recovery route, not just a locator that forces another
            // discovery round trip or a reread of already delivered bytes.
            if let Some(recovery) = state.get("recovery") {
                receipt["recovery"] = recovery.clone();
            }
            if let Some(scope) = state.get("recovery_scope") {
                receipt["recovery_scope"] = scope.clone();
            }
            if state["raw_output_artifact_retention_limit_hit"] == true {
                receipt["raw_output_artifact_retention_limit_hit"] = JsonValue::Bool(true);
                // The flag alone does not say the retained log is only a prefix.
                for key in ["raw_output_artifact_retention_limit_reason", "missing_bytes_reason"] {
                    if let Some(value) = state.get(key).filter(|value| value.is_string()) {
                        receipt[key] = value.clone();
                    }
                }
            }
            items.push(FunctionCallOutputContentItem::InputText {
                text: receipt.to_string(),
            });
        }
    }
    items
}

fn failed_code_mode_cell_item(
    call_id: &str,
    response: &RuntimeResponse,
    duration: Duration,
) -> Option<DynamicToolCallItem> {
    let (cell_id, state, status, error) = match response {
        RuntimeResponse::Result {
            cell_id,
            error_text: Some(error),
            ..
        } if observation_failed(response) => (
            cell_id.as_str(),
            "in_progress",
            DynamicToolCallStatus::InProgress,
            Some(bounded_failed_cell_error(error)),
        ),
        RuntimeResponse::Result {
            cell_id,
            error_text: Some(error),
            ..
        } => (
            cell_id.as_str(),
            "failed",
            DynamicToolCallStatus::Failed,
            Some(bounded_failed_cell_error(error)),
        ),
        RuntimeResponse::Terminated { cell_id, .. } => (
            cell_id.as_str(),
            "terminated",
            DynamicToolCallStatus::Failed,
            Some("code-mode cell terminated before completion".to_string()),
        ),
        RuntimeResponse::Yielded { cell_id, .. } => (
            cell_id.as_str(),
            "in_progress",
            DynamicToolCallStatus::InProgress,
            None,
        ),
        RuntimeResponse::ExplicitYield { cell_id, .. } => (
            cell_id.as_str(),
            "yielded",
            DynamicToolCallStatus::InProgress,
            None,
        ),
        RuntimeResponse::Result {
            cell_id,
            error_text: None,
            ..
        } => (
            cell_id.as_str(),
            "completed",
            DynamicToolCallStatus::Completed,
            None,
        ),
    };

    // A terminal cell has a known empty content list: its payload is carried by
    // the tool response, not this lifecycle item. Match the persisted response
    // event's Vec so live and replayed full history serialize identically.
    // In-progress cells still have unknown content.
    let content_items = match status {
        DynamicToolCallStatus::InProgress => None,
        DynamicToolCallStatus::Completed | DynamicToolCallStatus::Failed => Some(Vec::new()),
    };
    Some(DynamicToolCallItem {
        id: format!("code-mode-cell:{cell_id}"),
        namespace: Some(FAILED_CELL_ITEM_NAMESPACE.to_string()),
        tool: FAILED_CELL_ITEM_TOOL.to_string(),
        arguments: serde_json::json!({
            "call_id": call_id,
            "cell_id": cell_id,
            "state": state,
        }),
        success: match status {
            DynamicToolCallStatus::InProgress => None,
            DynamicToolCallStatus::Completed => Some(true),
            DynamicToolCallStatus::Failed => Some(false),
        },
        status,
        content_items,
        error,
        duration: Some(duration),
    })
}

fn bounded_failed_cell_error(error: &str) -> String {
    if error.len() <= MAX_FAILED_CELL_ERROR_BYTES {
        return error.to_string();
    }

    let content_limit =
        MAX_FAILED_CELL_ERROR_BYTES.saturating_sub(FAILED_CELL_ERROR_TRUNCATION_MARKER.len());
    let mut end = content_limit.min(error.len());
    while end > 0 && !error.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{}", &error[..end], FAILED_CELL_ERROR_TRUNCATION_MARKER)
}

pub(super) async fn emit_failed_code_mode_cell_item(
    exec: &ExecContext,
    call_id: &str,
    response: &RuntimeResponse,
    started_at: std::time::Instant,
) {
    let Some(item) = failed_code_mode_cell_item(call_id, response, started_at.elapsed()) else {
        return;
    };
    if item.status == DynamicToolCallStatus::InProgress {
        exec.session
            .emit_turn_item_started(exec.turn.as_ref(), &TurnItem::DynamicToolCall(item))
            .await;
    } else {
        exec.session
            .emit_turn_item_completed(exec.turn.as_ref(), TurnItem::DynamicToolCall(item))
            .await;
    }
}

fn attach_pending_retention(output: &mut FunctionToolOutput, cell_id: &CellId, call_id: &str) {
    let receipt = serde_json::json!({"canonical_retention": {
        "status": "pending", "cell_id": cell_id.as_str(), "observation_call_id": call_id,
        "retry_safe": false,
        "notice": "The terminal response is captured, but accepted canonical storage has not settled. Its existing writer still owns the evidence; do not replay external effects."
    }});
    output.essential_inline.insert(
        "canonical_retention".into(),
        receipt["canonical_retention"].clone(),
    );
    let item = FunctionCallOutputContentItem::InputText {
        text: receipt.to_string(),
    };
    output.body.push(item.clone());
    if let Some(canonical) = &mut output.canonical_body {
        canonical.push(item);
    }
}

fn merge_code_mode_signal(mut output: FunctionToolOutput, signal: JsonValue) -> FunctionToolOutput {
    if let (Some(existing), Some(additional)) = (
        output
            .sampling_request_signal
            .as_mut()
            .and_then(JsonValue::as_object_mut),
        signal.as_object(),
    ) {
        existing.extend(additional.clone());
    } else {
        output.sampling_request_signal = Some(signal);
    }
    output
}

fn fold_nested_required_terminal(
    output: FunctionToolOutput,
    terminal: CodeModeNestedTerminal,
) -> FunctionToolOutput {
    let (output, outcome) = match terminal.cause {
        RequiredToolTerminalCause::Blocked => (
            output.with_skip_disposition(ToolOutputSkipDisposition::BlockingRequiredOperation),
            "blocked",
        ),
        RequiredToolTerminalCause::Failure => {
            (output.with_outcome(ToolOutputOutcome::Failure), "failure")
        }
    };
    // Failed dispatches carry the whole structured failure as their message;
    // the turn's final answer needs only its reason.
    let reason = serde_json::from_str::<JsonValue>(&terminal.message)
        .ok()
        .and_then(|failure| {
            failure
                .pointer("/tool_failure/message")
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
        })
        .unwrap_or(terminal.message);
    merge_code_mode_signal(
        output,
        serde_json::json!({
            "outcome": outcome,
            "nested_ordinal": terminal.ordinal,
            "nested_terminal_reason": reason,
        }),
    )
}

fn required_nested_tool_terminal_cause(
    outcome_context: ToolOutputOutcomeContext,
    signal: Option<&JsonValue>,
) -> Option<RequiredToolTerminalCause> {
    required_tool_terminal_cause(outcome_context, signal)
}

fn runtime_response_cell_id(response: &RuntimeResponse) -> &str {
    match response {
        RuntimeResponse::Yielded { cell_id, .. }
        | RuntimeResponse::ExplicitYield { cell_id, .. }
        | RuntimeResponse::Terminated { cell_id, .. }
        | RuntimeResponse::Result { cell_id, .. } => cell_id.as_str(),
    }
}

fn response_needs_retained_nested_results(response: &RuntimeResponse) -> bool {
    match response {
        // Progress and synthetic activity are not acknowledgment of nested
        // effects. Hand their receipts to the model before draining the packet.
        RuntimeResponse::Yielded { .. } | RuntimeResponse::ExplicitYield { .. } => true,
        RuntimeResponse::Terminated { .. } => true,
        RuntimeResponse::Result {
            content_items,
            error_text,
            ..
        } => error_text.is_some() || content_items.is_empty(),
    }
}

fn nested_result_content_items(
    nested_results: Vec<CodeModeNestedResultEvidence>,
    presentations: &std::collections::BTreeMap<usize, (String, bool)>,
) -> Vec<FunctionCallOutputContentItem> {
    nested_results
        .into_iter()
        .map(|result| {
            let (text, output_truncated) = presentations.get(&result.ordinal)
                .map(|(text, truncated)| (text.as_str(), *truncated))
                .unwrap_or((&result.output, result.output_truncated));
            let value = serde_json::from_str(text)
                .unwrap_or_else(|_| JsonValue::String(text.to_owned()));
            let value = model_visible_nested_result(&ToolName::plain(&result.tool_name), value);
            FunctionCallOutputContentItem::InputText {
                text: serde_json::json!({
                    "call_id": result.call_id,
                    "tool_name": result.tool_name,
                    "output_truncated": output_truncated,
                    "result": value,
                })
                .to_string(),
            }
        })
        .collect()
}

/// Reference only complete source bodies already present in one admitted item.
/// Metadata and unprinted siblings remain explicit; raw JS and canonical nested
/// receipts are unchanged. Short bodies cost less than a reference.
fn compact_emitted_native_read(entry: &JsonValue, emitted: &[&str]) -> Option<JsonValue> {
    if entry["failed"] != false
        || !matches!(entry["tool_name"].as_str(), Some("read_file" | "read_tool_output"))
    {
        return None;
    }
    let result = entry.pointer("/outcome/result")?;
    if result["complete"] != true || emitted.is_empty() {
        return None;
    }
    // Preserve the existing smaller whole-result reference when exact JSON
    // was printed (for example an unregistered clone of the native packet).
    let serialized = result.to_string();
    if emitted.iter().any(|item| item.contains(&serialized)) {
        return None;
    }
    let mut presentation = result.clone();
    let mut changed = false;
    for row in presentation.get_mut("results")?.as_array_mut()? {
        if row["status"] != "ok" || row["complete"] != true {
            continue;
        }
        changed |= compact_emitted_source_text(row, emitted);
        if row["selector"]["kind"] == "search"
            && let Some(ranges) = row.pointer_mut("/value/hydrated_ranges").and_then(JsonValue::as_array_mut)
        {
            for range in ranges {
                changed |= compact_emitted_source_text(range, emitted);
            }
        }
    }
    changed.then_some(presentation)
}

fn compact_emitted_source_text(row: &mut JsonValue, emitted: &[&str]) -> bool {
    let Some(text) = row.get("text").and_then(JsonValue::as_str) else { return false; };
    if text.len() < 256 {
        return false;
    }
    let found = emitted.iter().any(|item| item.contains(text))
        || serde_json::to_string(text).is_ok_and(|escaped| {
            emitted.iter().any(|item| item.contains(&escaped[1..escaped.len() - 1]))
        });
    if !found {
        return false;
    }
    let reference = serde_json::json!({
        "already_emitted_in_cell": true,
        "canonical_bytes": text.len(),
        "canonical_sha256": hex::encode(Sha256::digest(text.as_bytes())),
    });
    let Some(row) = row.as_object_mut() else { return false; };
    row.remove("text");
    row.insert("text_reference".into(), reference);
    true
}

/// Keep an index entry, not a second copy, of a settled successful result.
/// A result naming its own complete retained artifact becomes that artifact
/// reference whether or not the script printed it: text()-rendered bodies and
/// store()d results never contain the exact JSON, so failed cells re-embedded
/// such read_file bodies verbatim. Any other result is referenced only when
/// its exact JSON was printed; that output remains in the canonical cell artifact.
fn compact_emitted_packet_recovery(mut entry: JsonValue, emitted: &str) -> JsonValue {
    if entry["failed"] != false {
        return entry;
    }
    let Some(result) = entry.pointer("/outcome/result") else {
        return entry;
    };
    if let Some(reference) = retained_artifact_reference(result) {
        entry["outcome"] = reference;
        return entry;
    }
    if emitted.is_empty() {
        return entry;
    }
    let serialized = result.to_string();
    if serialized.len() >= 32 && emitted.contains(&serialized) {
        entry["outcome"] = serde_json::json!({
            "already_emitted_in_cell": true,
            "canonical_sha256": hex::encode(Sha256::digest(serialized.as_bytes())),
            "canonical_bytes": serialized.len(),
            "notice": "Exact result appears earlier in this cell output and its canonical artifact; do not replay the call.",
        });
    } else if entry["tool_name"] == "exec_command"
        && result["process_exited"] == true
        && result["exit_code"] == 0
        && result.get("session_id").is_none_or(JsonValue::is_null)
    {
        // Preserve the existing native recovery representation: exact raw
        // prefixes and a lossless suffix, with every control field unchanged.
        let mut presentation = result.clone();
        for field in ["stdout", "stderr", "output"] {
            let Some(body) = presentation[field].as_str() else { continue; };
            if body.len() < 512 { continue; }
            let probe_end = ceil_char_boundary(body, 256);
            let Some(start) = emitted.find(&body[..probe_end]) else { continue; };
            let available = &emitted[start..];
            let length = floor_char_boundary(body, body.bytes().zip(available.bytes())
                .take_while(|(left, right)| left == right).count());
            let projected = emitted_command_prefix(start, &body[..length], &body[length..]);
            if projected.to_string().len() < serde_json::to_string(body).map_or(0, |s| s.len()) {
                presentation[field] = projected;
            }
        }
        entry["outcome"]["result"] = presentation;
    }
    entry
}

/// JSON escaping is a display concern. The canonical directory keeps its
/// native strings/raw-prefix protocol for existing artifact consumers.
fn compact_escaped_command_display(entry: &mut JsonValue, emitted: &str) -> bool {
    if emitted.is_empty()
        || entry["failed"] != false
        || !matches!(entry["tool_name"].as_str(), Some("exec_command" | "write_stdin"))
    {
        return false;
    }
    let Some(result) = entry.pointer_mut("/outcome/result") else { return false; };
    let mut compacted = false;
    for field in ["stdout", "stderr", "output"] {
        let Some(body) = result[field].as_str().filter(|body| body.len() >= 512) else {
            continue;
        };
        let Ok(escaped) = serde_json::to_string(body) else { continue };
        let projected = if let Some(start) = exact_emitted_offset(body, emitted) {
            emitted_command_prefix(start, body, "")
        } else if let Some(start) = exact_emitted_offset(&escaped, emitted) {
            // Include the quotes. Decode before checking the original body.
            serde_json::json!({
                "emitted_json_string": {
                    "source": "earlier_cell_output_utf8",
                    "source_definition": "UTF-8 input_text cell content items joined with LF; omit non-text items, the script wrapper header, and this recovery directory. Slice start_byte..start_byte+encoded_bytes and JSON-decode the string.",
                    "start_byte": start,
                    "encoded_bytes": escaped.len(),
                    "canonical_bytes": body.len(),
                    "canonical_sha256": hex::encode(Sha256::digest(body.as_bytes())),
                },
            })
        } else {
            continue;
        };
        if projected.to_string().len() < escaped.len() {
            result[field] = projected;
            compacted = true;
        }
    }
    compacted
}

fn emitted_command_prefix(start: usize, prefix: &str, suffix: &str) -> JsonValue {
    serde_json::json!({
        "emitted_prefix": {
            "source": "earlier_cell_output_utf8",
            "source_definition": "UTF-8 input_text cell content items joined with LF; omit non-text items, Script failed wrapper header, and this recovery directory. Slice start_byte..start_byte+canonical_bytes, verify SHA-256, then append suffix.",
            "start_byte": start,
            "canonical_bytes": prefix.len(),
            "canonical_sha256": hex::encode(Sha256::digest(prefix.as_bytes())),
        },
        "suffix": suffix,
    })
}

fn exact_emitted_offset(expected: &str, emitted: &str) -> Option<usize> {
    if expected.len() < 32 {
        return None;
    }
    let probe = &expected[..floor_char_boundary(expected, 32)];
    emitted.match_indices(probe).take(32).find_map(|(start, _)| {
        (emitted.as_bytes().get(start..start.saturating_add(expected.len()))
            == Some(expected.as_bytes())).then_some(start)
    })
}

/// Fold exact stream copies only in a completed failed command's display.
/// The canonical recovery directory keeps the original keyed streams.
fn compact_exact_failed_command_streams(entry: &mut JsonValue) -> bool {
    if entry["failed"] != true
        || !matches!(
            entry["tool_name"].as_str(),
            Some("exec_command" | "write_stdin")
        )
    {
        return false;
    }
    let Some(result) = entry
        .pointer_mut("/outcome/result")
        .and_then(JsonValue::as_object_mut)
    else {
        return false;
    };
    if result.get("execution_state").and_then(JsonValue::as_str) != Some("exited")
        || !result
            .get("exit_code")
            .and_then(JsonValue::as_i64)
            .is_some_and(|code| code != 0)
        || !["process_exited", "output_drained", "output_complete", "streams_complete"]
            .iter()
            .all(|field| result.get(*field) == Some(&JsonValue::Bool(true)))
        || result.get("session_id").is_some_and(|value| !value.is_null())
        || result.contains_key("stream_utf8_byte_ranges_in_output")
    {
        return false;
    }
    let (Some(output), Some(stdout), Some(stderr)) = (
        result.get("output").and_then(JsonValue::as_str),
        result.get("stdout").and_then(JsonValue::as_str),
        result.get("stderr").and_then(JsonValue::as_str),
    ) else {
        return false;
    };
    const MIN_STREAM_BYTES: usize = 256;
    if output.len() < MIN_STREAM_BYTES {
        return false;
    }
    let (stdout_range, stderr_range) = if output.strip_prefix(stdout) == Some(stderr) {
        (Some([0, stdout.len()]), Some([stdout.len(), output.len()]))
    } else if output.strip_prefix(stderr) == Some(stdout) {
        (Some([stderr.len(), output.len()]), Some([0, stderr.len()]))
    } else {
        // A range reconstructs the stream's bytes, not its position in the
        // process's write order. Leave interleaved or normalized streams keyed.
        let exact_range = |stream: &str| {
            (stream.len() >= MIN_STREAM_BYTES)
                .then(|| output.find(stream))
                .flatten()
                .map(|start| [start, start + stream.len()])
        };
        // Keep the established two-range encoding a partition of the display.
        // Otherwise retain the other stream verbatim and share the larger copy.
        match (exact_range(stdout), exact_range(stderr)) {
            (Some(_), Some(stderr_range)) if stderr.len() > stdout.len() => {
                (None, Some(stderr_range))
            }
            (Some(stdout_range), _) => (Some(stdout_range), None),
            (None, stderr_range) => (None, stderr_range),
        }
    };
    let mut ranges = serde_json::Map::new();
    for (name, range) in [("stdout", stdout_range), ("stderr", stderr_range)] {
        if let Some(range) = range {
            result.shift_remove(name);
            ranges.insert(name.to_owned(), serde_json::json!(range));
        }
    }
    if ranges.is_empty() {
        return false;
    }
    result.insert("stream_utf8_byte_ranges_in_output".into(), JsonValue::Object(ranges));
    true
}

fn is_complete_structured_read(result: &JsonValue) -> bool {
    result["source_sha256"].is_string()
        && result["complete"] == true
        && result["results"].as_array().is_some_and(|rows| {
            !rows.is_empty() && rows.iter().all(|row| {
                row["selector"]["kind"] == "structured" && row["complete"] == true
            })
        })
}

/// Move a bulky settled result out of an error packet, not out of custody.
async fn retain_bulk_failed_cell_result(exec: &ExecContext, entry: &mut JsonValue) {
    use crate::tools::command_output_artifact::ToolOutputArtifactId;
    use crate::tools::command_output_artifact::create_canonical_output_artifact_with_id;

    let Some(result) = entry.pointer("/outcome/result") else {
        return;
    };
    let summary_keys: &[&str] = match (entry["failed"].as_bool(), entry["tool_name"].as_str()) {
        (Some(false), Some("exec_command" | "write_stdin"))
            if result["execution_state"] == "exited"
                && result["process_exited"] == true
                && result["output_drained"] == true
                && result["exit_code"] == 0
                && result["session_id"].is_null()
                && result["error"].is_null()
                && result["tool_failure"].is_null()
                && result["pending_deferred_completions"].is_null()
                && result["output_reference"]["capture_complete"] == true =>
        {
            &[
                "execution_state",
                "process_exited",
                "exit_code",
                "output_drained",
                "output_reference",
            ]
        }
        (Some(false), Some("read_file"))
            if result["read_mode"] == "byte_ranges"
                && result["complete"] == true
                && matches!(result["encoding"].as_str(), Some("hex" | "base64")) =>
        {
            &[
                "path",
                "environment_id",
                "read_mode",
                "complete",
                "file_bytes",
                "file_revision",
                "readback_sha256",
            ]
        }
        (Some(false), Some("read_file"))
            if is_complete_structured_read(result) =>
        {
            &["path", "environment_id", "source_sha256", "complete", "file_complete"]
        }
        (Some(true), Some(tool))
            if (matches!(tool, "read_file" | "read_tool_output" | "list_files")
                && matches!(result["tool_failure"]["code"].as_str(), Some("invalid_input" | "failed"))
                && matches!(result["tool_failure"]["execution_state"].as_str(), Some("not_started" | "completed"))
                || result["payload_authority"] == "requested"
                    && result["tool_failure"]["code"] == "invalid_input"
                    && result["tool_failure"]["execution_state"] == "not_started")
                && result["tool_failure"]["effects"] == "none"
                && result["tool_failure"]["live_operations"].as_array().is_some_and(Vec::is_empty) =>
        {
            &["tool_failure", "payload_authority"]
        }
        _ => return,
    };
    let canonical = codex_tools::CanonicalToolResult::json(result.clone());
    // The operation-history envelope can push a plain NotFound beyond the
    // generic spill threshold. Keep its small exact receipt in the packet
    // rather than blocking error delivery on an artifact transaction.
    let inline_limit = if entry["tool_name"] == "read_file"
        && result["tool_failure"]["details"]["kind"] == "native_read_not_found"
    {
        4 * 1024
    } else {
        2048
    };
    if canonical.exact_bytes <= inline_limit {
        return;
    }
    let mut summary: serde_json::Map<String, JsonValue> = summary_keys
        .iter()
        .filter_map(|key| result.get(*key).map(|value| ((*key).to_string(), value.clone())))
        .collect();
    // Keep the typed cause, correction, and any actionable retry history
    // inline. Spill only if the normal failure projection pays for the locator.
    if entry["failed"] == true
        && (!codex_code_mode::omit_first_failure_history(&mut summary)
            || serde_json::to_vec(&summary).map_or(true, |bytes| {
                (bytes.len() as u64).saturating_add(1024) >= canonical.exact_bytes
            }))
    {
        return;
    }
    let artifact = create_canonical_output_artifact_with_id(
        &exec.turn.config.codex_home,
        &exec.session.thread_id.to_string(),
        &canonical,
        ToolOutputArtifactId::new(),
    )
    .await;
    let Some(id) = artifact.artifact_id().filter(|_| artifact.complete) else {
        // The inline copy was already admitted; never trade it for a failed
        // or pending artifact write.
        return;
    };
    if let Some(call_id) = entry["call_id"].as_str() {
        exec.session
            .register_tool_artifact_origin(
                id.clone(),
                call_id.to_owned(),
                canonical.exact_bytes,
                canonical.sha256.clone(),
            )
            .await;
    }
    entry["outcome"] = serde_json::json!({
        "summary": summary,
        "artifact_id": id,
        "canonical_sha256": canonical.sha256,
        "canonical_bytes": canonical.exact_bytes,
        "recovery": {"tool":"read_tool_output","arguments": {
            "artifact_id":id,
            "selectors":[{"kind":"bytes","start":0,"end":canonical.exact_bytes}]
        }},
    });
}

/// The recovery route of a result whose own retained artifact holds its bytes.
/// An explicitly incomplete retention cannot stand in for the result.
fn retained_artifact_reference(result: &JsonValue) -> Option<JsonValue> {
    let artifact_id = result
        .get("artifact_id")
        .and_then(JsonValue::as_str)
        .filter(|id| !id.is_empty())?;
    if result.get("retained_artifact_complete") == Some(&JsonValue::Bool(false)) {
        return None;
    }
    // A locator alone is not a callable recovery recipe. Reuse the producer's
    // exact selectors: command logs support lines, not arbitrary byte ranges,
    // and a selected source read need not authorize recovering the whole file.
    let results = result.get("results")?.as_array()?;
    if results.is_empty()
        || results.len() > crate::tools::handlers::read_tool_output_spec::READ_TOOL_OUTPUT_MAX_SELECTORS
    {
        return None;
    }
    let selectors = results
        .iter()
        .map(|result| {
            serde_json::from_value::<crate::tools::command_output_artifact::ToolOutputSelector>(
                result.get("selector")?.clone(),
            )
            .ok()
        })
        .collect::<Option<Vec<_>>>()?;
    let mut reference = serde_json::json!({
        "artifact_id": artifact_id,
        "recovery": {"tool": "read_tool_output", "arguments": {
            "artifact_id": artifact_id, "selectors": selectors,
        }},
    });
    // A descendant's artifact stays in that descendant's store. Compacting
    // its packet must not turn the same recovery into a current-thread lookup.
    if let Some(source_thread_id) = result.get("source_thread_id").and_then(JsonValue::as_str) {
        reference["source_thread_id"] = source_thread_id.into();
        reference["recovery"]["arguments"]["source_thread_id"] = source_thread_id.into();
    }
    if let Some(sha256) = result.get("canonical_sha256").and_then(JsonValue::as_str) {
        reference["canonical_sha256"] = sha256.into();
    }
    if let Some(bytes) = result.get("canonical_bytes").and_then(JsonValue::as_u64) {
        reference["canonical_bytes"] = bytes.into();
    }
    Some(reference)
}

#[expect(
    clippy::too_many_arguments,
    reason = "Rendering consumes output budgets, timing, feedback, and terminal evidence together"
)]
fn format_runtime_response(
    response: RuntimeResponse,
    requested_tokens: usize,
    hard_limit: usize,
    original_image_detail_supported: bool,
    started_at: std::time::Instant,
    post_tool_use_feedback: Vec<FunctionCallOutputContentItem>,
    nested_results: Vec<CodeModeNestedResultEvidence>,
    nested_presentations: std::collections::BTreeMap<usize, (String, bool)>,
    nested_recovery_preview: Option<(usize, String)>,
    preserve_emitted_prefix_offsets: bool,
    required_terminal: Option<CodeModeNestedTerminal>,
    recovery_whole_limit: Option<usize>,
    command_states: &[JsonValue],
    completed_cleanly: bool,
    no_nested_calls: bool,
    all_nested_calls_without_effects: bool,
) -> FunctionToolOutput {
    let continuation_owner_key = match &response {
        RuntimeResponse::Yielded { cell_id, .. }
        | RuntimeResponse::ExplicitYield { cell_id, .. }
        | RuntimeResponse::Terminated { cell_id, .. }
        | RuntimeResponse::Result { cell_id, .. } => cell_id.to_string(),
    };
    let execution_unknown = observation_failed(&response);
    let observed_terminal_result = matches!(&response, RuntimeResponse::Result { .. });
    let script_status = format_script_status(&response);
    let output_loss = match &response {
        RuntimeResponse::Result { output_loss, .. } => output_loss.clone(),
        _ => None,
    };
    let yielded = matches!(
        &response,
        RuntimeResponse::Yielded { .. } | RuntimeResponse::ExplicitYield { .. }
    );
    // A yielded cell still owns its work. Publish required failures with its
    // terminal response, even if a nested call finishes just after yielding.
    let required_terminal = if yielded { None } else { required_terminal };
    let (mut content_items, mut outcome, mut success, mut script_error) = match response {
        RuntimeResponse::Yielded { content_items, .. }
        | RuntimeResponse::ExplicitYield { content_items, .. } => {
            let content_items = into_function_call_output_content_items(content_items);
            (content_items, OutputOutcome::Success, true, None)
        }
        RuntimeResponse::Terminated { content_items, .. } => {
            let content_items = into_function_call_output_content_items(content_items);
            (content_items, OutputOutcome::Failure, false, None)
        }
        RuntimeResponse::Result {
            content_items,
            error_text,
            ..
        } => {
            let content_items = into_function_call_output_content_items(content_items);
            let success = error_text.is_none();
            let outcome = if success {
                OutputOutcome::Success
            } else {
                OutputOutcome::Failure
            };
            (content_items, outcome, success, error_text)
        }
    };
    // Only output the script itself produced, before host-generated nested
    // results, settlements, feedback or truncation notices are merged in.
    let script_output_delivered = content_items.iter().any(|item| {
        !matches!(item, FunctionCallOutputContentItem::InputText { text } if text.trim().is_empty())
    });

    // Host-generated helper envelopes identify the exact automatically emitted
    // item. Keep its full evidence under the existing canonical artifact owner,
    // independently of the bounded model diagnostic. Never infer this custody
    // from script-printed marker text or from a partial/admission-lost item.
    let mut helper_failure = script_error.as_deref()
        .and_then(|error| serde_json::from_str::<JsonValue>(error).ok())
        .filter(|receipt| receipt["kind"] == "code_mode_helper_failure" && receipt["version"] == 1);
    let helper_evidence = helper_failure.as_mut().and_then(|receipt| {
        let prefix = receipt["evidence_prefix"].as_str()?;
        let bytes = receipt["evidence_bytes"].as_u64()?;
        let index = content_items.iter().rposition(|item| matches!(item,
            FunctionCallOutputContentItem::InputText { text }
                if text.starts_with(prefix) && text.len() as u64 == bytes))?;
        receipt.as_object_mut()?.remove("evidence_prefix");
        Some(content_items.remove(index))
    });
    if let Some(receipt) = &mut helper_failure {
        script_error = Some(receipt["diagnostic"].as_str().unwrap_or("dependency graph failed").to_owned());
        receipt["evidence_output_available"] = JsonValue::Bool(helper_evidence.is_some());
        receipt["notice"] = "All started nodes settled; do not replay completed work. Recover only needed node selectors from the canonical cell-output artifact; unavailable evidence is not permission to rerun effects.".into();
    }

    // Read only the runtime's error envelope, never script-printed output.
    // Reuse the existing nested-result ledger rather than maintaining another
    // effect journal. A returned result proves observation, not rollback.
    let store_commit_failure = script_error
        .as_deref()
        .and_then(|error| serde_json::from_str::<JsonValue>(error).ok())
        .filter(|receipt| {
            receipt.get("kind").and_then(JsonValue::as_str)
                == Some("code_mode_store_commit_failure")
                && receipt.get("version").and_then(JsonValue::as_u64) == Some(1)
        })
        .map(|mut receipt| {
            receipt["automatic_replay_allowed"] = JsonValue::Bool(false);
            receipt["observed_nested_call_ids"] = serde_json::json!(
                nested_results
                    .iter()
                    .map(|result| &result.call_id)
                    .collect::<Vec<_>>()
            );
            // Retention is bounded: absent IDs are unknown, not unexecuted.
            receipt["nested_effect_inventory_complete"] = JsonValue::Bool(false);
            receipt
        });
    let canonical_nested = nested_results
        .iter()
        .map(|result| FunctionCallOutputContentItem::InputText {
            text: serde_json::to_string(result).unwrap_or_default(),
        })
        .collect::<Vec<_>>();
    // An uncaught nested rejection is rethrown as the script error, which
    // already carries its complete message; the retained copy only repeats it.
    // So does a copy of a result the script printed before it failed.
    let emitted = if nested_results.is_empty() {
        String::new()
    } else {
        code_mode_text_content(&content_items)
    };
    let reported_failure_ordinal = script_error.as_deref()
        .and_then(|error| unique_reported_native_failure(&nested_results, error));
    let nested_results = nested_results
        .into_iter()
        .filter(|result| {
            !(result.failed
                && script_error
                    .as_deref()
                    .is_some_and(|error| error.contains(result.output.as_str())
                        || reported_failure_ordinal == Some(result.ordinal)))
        })
        // Structured outlines require the complete delivered projection below;
        // their bounded diagnostic prefix cannot establish result identity.
        .filter(|result| result.printed_read_projection.is_some()
            || !nested_result_already_emitted(result, &emitted))
        .collect::<Vec<_>>();
    // Keep the complete print projection and the exact inline item together.
    // The diagnostic may already be bounded; it cannot establish identity.
    let printed_read_duplicates = nested_results.iter().filter_map(|result| {
        let projection = result.printed_read_projection.as_ref()?;
        let item = nested_result_content_items(vec![result.clone()], &nested_presentations)
            .into_iter().next()?;
        match item {
            FunctionCallOutputContentItem::InputText { text } => Some((projection.clone(), text)),
            _ => None,
        }
    }).collect::<Vec<_>>();
    content_items.extend(nested_result_content_items(nested_results, &nested_presentations));
    let feedback_start = content_items.len();
    content_items.extend(post_tool_use_feedback);
    let mut diagnostic = required_terminal.as_ref().map(|terminal| {
        success = false;
        outcome = match terminal.cause {
            RequiredToolTerminalCause::Blocked => OutputOutcome::Skipped,
            RequiredToolTerminalCause::Failure => OutputOutcome::Failure,
        };
        format!("Required nested tool outcome: {}", terminal.message)
    });
    // A failed host observation cannot prove the absence of nested effects.
    // Store-commit failures keep their own, more restrictive recovery receipt.
    let failed_before_any_call = !execution_unknown
        && no_nested_calls
        && script_error.is_some()
        && store_commit_failure.is_none();
    let without_nested_effects = observed_terminal_result
        && !execution_unknown
        && !no_nested_calls
        && all_nested_calls_without_effects
        && store_commit_failure.is_none();
    let cell_failure_recovery = (!success).then(|| {
        if failed_before_any_call {
            serde_json::json!({
                "nested_effects": "none",
                "next_action": "correct_script_then_resubmit_only_intended_work",
            })
        } else if without_nested_effects {
            serde_json::json!({
                "nested_effects": "none",
                "next_action": "address_failure_and_continue_only_needed_work",
            })
        } else {
            serde_json::json!({
                "nested_effects": "possible",
                "retry_safe": false,
                "next_action": "inspect_retained_results_and_resume_only_unresolved_work",
                "inspect": {
                    "tool": "read_file",
                    "arguments": {
                        "path": "context:resume-state",
                        "resume_filter": {"parent_cell_id": continuation_owner_key},
                    },
                },
            })
        }
    });
    if let Some(error_text) = script_error {
        let script_error = format!("Script error:\n{error_text}");
        match &mut diagnostic {
            Some(diagnostic) => {
                diagnostic.push('\n');
                diagnostic.push_str(&script_error);
            }
            None => diagnostic = Some(script_error),
        }
    }
    if let Some(recovery) = &cell_failure_recovery {
        let guidance = if failed_before_any_call {
            "No nested calls started. Correct the script and resubmit only the intended work."
        } else if without_nested_effects {
            "Nested calls had no external effects. Address the reported failure only if needed; reuse successful results."
        } else {
            "Inspect retained results and live command handles before resuming only failed or unresolved work. Preserve successful siblings; do not replay the cell."
        };
        let diagnostic = diagnostic.get_or_insert_with(String::new);
        if !diagnostic.is_empty() {
            diagnostic.push_str("\n\n");
        }
        diagnostic.push_str(guidance);
        diagnostic.push_str(" Failure does not authorize rerunning benchmarks or expanding scope. Respect the latest user pause or stop.");
        // Keep the same actionable control in the canonical cell output.
        diagnostic.push_str(&format!("\n{{\"cell_failure_recovery\":{recovery}}}"));
    }
    let diagnostic_index = diagnostic.map(|text| {
        // A projected command prefix addresses bytes from the start of
        // emitted cell text. Keep that layout when a receipt uses it; in
        // other failures show the diagnostic before the retained results.
        let index = if preserve_emitted_prefix_offsets { content_items.len() } else { 0 };
        content_items.insert(index, FunctionCallOutputContentItem::InputText { text });
        index
    });
    sanitize_image_detail_items(original_image_detail_supported, &mut content_items);
    let mut canonical_content_items = content_items.clone();
    canonical_content_items.extend(canonical_nested);
    if let Some((index, text)) = nested_recovery_preview {
        let index = feedback_start + index;
        let index =
            index + usize::from(diagnostic_index.is_some_and(|diagnostic| diagnostic <= index));
        // One serialized JSON line replaces one line. Omission selectors still
        // address the exact canonical directory, not this display projection.
        content_items[index] = FunctionCallOutputContentItem::InputText { text };
    }
    // The saved artifact includes a four-line status prefix (three header lines
    // plus the item separator), and optionally one output-loss metadata line.
    let line_offset = script_status.lines().count() + 3 + usize::from(output_loss.is_some());
    let mut helper_recovery_selector = None;
    if let Some(receipt) = &mut helper_failure {
        if let Some(FunctionCallOutputContentItem::InputText { text }) = &helper_evidence {
            let text_only = canonical_content_items.iter().all(|item|
                matches!(item, FunctionCallOutputContentItem::InputText { .. }));
            let start = text_only.then(|| {
                let prefix = code_mode_text_content(&canonical_content_items);
                // The two summary newlines below precede this canonical-only item.
                line_offset + prefix.bytes().filter(|byte| *byte == b'\n').count()
                    + usize::from(!prefix.is_empty()) + 3
            });
            if let Some(nodes) = receipt["nodes"].as_array_mut() {
                for node in nodes {
                    if let (Some(start), Some(relative)) = (start, node["evidence_line"].as_u64()) {
                        let line = start + relative.saturating_sub(1) as usize;
                        node["selector"] = serde_json::json!({"kind":"lines", "start":line, "end":line});
                    }
                    if let Some(node) = node.as_object_mut() { node.remove("evidence_line"); }
                }
            }
            let selector = match start {
                Some(start) => serde_json::json!({"kind":"lines", "start":start,
                    "end":start + text.lines().count().saturating_sub(1)}),
                None => {
                    // Mixed-modality canonical output is a JSON item array,
                    // not line-oriented text. Address the exact helper item.
                    let index = canonical_content_items.len() + 1 + usize::from(output_loss.is_some());
                    serde_json::json!({"kind":"json_pointer", "pointer":format!("/{index}/text")})
                }
            };
            receipt["evidence_selector"] = selector.clone();
            helper_recovery_selector = Some(selector);
        }
        if let Some(index) = diagnostic_index {
            let summary = format!("\nHelper summary:\n{receipt}");
            if let FunctionCallOutputContentItem::InputText { text } = &mut content_items[index] {
                text.push_str(&summary);
            }
            if let FunctionCallOutputContentItem::InputText { text } = &mut canonical_content_items[index] {
                text.push_str(&summary);
            }
        }
    }
    canonical_content_items.extend(helper_evidence);
    let total_lines = line_offset
        + code_mode_text_content(&canonical_content_items)
            .lines()
            .count();
    let output_loss_item = output_loss.as_ref().map(|loss| {
        FunctionCallOutputContentItem::InputText {
            text: serde_json::json!({
                "output_complete": false,
                "output_loss": loss,
                "discarded_output_recoverable": false,
            }).to_string(),
        }
    });
    let status_item = (yielded || !success).then(|| FunctionCallOutputContentItem::InputText {
        text: script_status.clone(),
    });
    let whole_limit = recovery_whole_limit.filter(|_| success && !yielded);
    let truncate = |items, budget, hard, whole| truncate_code_mode_result_at_lines(
        items, Some(budget), outcome, hard, diagnostic_index,
        Some((line_offset, total_lines)), whole,
    );
    let missing_controls = |items: &[FunctionCallOutputContentItem]| {
        if command_states.is_empty() {
            return Vec::new();
        }
        command_control_receipts(command_states, &code_mode_text_content(items), completed_cleanly)
    };
    let packet_token_limit = requested_tokens.min(hard_limit);
    let fit = |items: Vec<FunctionCallOutputContentItem>, limit, hard, whole, has_recovery| {
        let initial_controls = missing_controls(&items);
        if has_recovery {
            // The final admission notice is attached after rendering. Charge
            // status, loss and command controls before fitting discretionary
            // text into the remaining space; never cut an owned handle.
            fit_code_mode_controls(items, status_item.as_ref(), output_loss_item.as_ref(),
                limit, initial_controls, truncate, missing_controls)
        } else if command_states.is_empty() {
            (truncate(items, limit, hard, whole), Vec::new())
        } else if initial_controls.is_empty() {
            let candidate = truncate(items.clone(), limit, hard, whole);
            let missing = missing_controls(&candidate.0);
            if missing.is_empty() {
                (candidate, missing)
            } else {
                fit_code_mode_controls(items, status_item.as_ref(), output_loss_item.as_ref(),
                    limit, missing, truncate, missing_controls)
            }
        } else {
            fit_code_mode_controls(items, status_item.as_ref(), output_loss_item.as_ref(),
                limit, initial_controls, truncate, missing_controls)
        }
    };
    let fit_with_recovery = |items| {
        const CELL_RECOVERY_NOTICE_RESERVE_TOKENS: usize = 192;
        let limit = packet_token_limit.saturating_sub(CELL_RECOVERY_NOTICE_RESERVE_TOKENS);
        fit(items, limit, limit, Some(limit), true)
    };
    let fits_by_bytes = command_states.is_empty()
        && packet_token_limit > 0
        && content_items.iter().try_fold(0usize, |size, item| {
            let bytes = match item {
                FunctionCallOutputContentItem::InputText { text } => text.len().saturating_add(1),
                _ => 0,
            };
            let size = size.saturating_add(bytes);
            (size <= packet_token_limit).then_some(size)
        }).is_some();
    let ((mut content_items, visible_output_truncated, omitted_lines), command_controls) =
        if helper_recovery_selector.is_some() {
            fit_with_recovery(content_items)
        } else if fits_by_bytes {
            ((content_items, false, Vec::new()), Vec::new())
        } else {
            // Preserve the existing whole-fit allowance before reserving
            // space for a notice that is needed only on the clipped path.
            let candidate = fit(content_items.clone(), requested_tokens, hard_limit, whole_limit, false);
            if (candidate.0).1 { fit_with_recovery(content_items) } else { candidate }
        };
    // Check the final delivered items, not the pre-truncation script output.
    // A cut or modified print cannot prove that the entire projection arrived.
    for (projection, diagnostic) in printed_read_duplicates {
        if content_items.iter().any(|item| matches!(item,
            FunctionCallOutputContentItem::InputText { text } if text == &projection))
            && let Some(index) = content_items.iter().position(|item| matches!(item,
                FunctionCallOutputContentItem::InputText { text } if text == &diagnostic))
        {
            content_items.remove(index);
        }
    }
    let semantic_evidence = serde_json::json!({
        "status": &script_status,
        "content_items": &content_items,
        "output_loss": &output_loss,
    });
    if let Some(metadata) = output_loss_item {
        content_items.insert(0, metadata.clone());
        canonical_content_items.insert(0, metadata);
    }
    let elapsed = started_at.elapsed();
    if let Some(status) = status_item {
        content_items.insert(0, status);
    }
    content_items.extend(command_controls);
    prepend_script_status(&mut canonical_content_items, &script_status, elapsed);
    let typed_outcome = match (yielded, outcome) {
        (true, _) => codex_tools::ToolOutputOutcome::Yielded,
        (false, OutputOutcome::Success) => codex_tools::ToolOutputOutcome::Success,
        (false, OutputOutcome::Failure) => codex_tools::ToolOutputOutcome::Failure,
        (false, OutputOutcome::TimedOut) => codex_tools::ToolOutputOutcome::TimedOut,
        (false, OutputOutcome::Skipped) => codex_tools::ToolOutputOutcome::Skipped,
    };
    let mut sampling_request_signal = if success {
        crate::tools::context::semantic_evidence_sampling_signal(semantic_evidence)
    } else {
        crate::tools::context::semantic_failure_sampling_signal(semantic_evidence)
    };
    if yielded {
        // As for a polled process: output delivered by a still-running cell
        // is a new observation, not an unproductive poll.
        sampling_request_signal["process_observation_progress"] =
            JsonValue::Bool(script_output_delivered);
    }
    let mut output = FunctionToolOutput::from_content(content_items, Some(success))
        .with_canonical_body(canonical_content_items)
        .with_outcome(typed_outcome)
        .with_sampling_request_signal(sampling_request_signal)
        .with_deterministic_continuation_owner_key(continuation_owner_key);
    if let Some(recovery) = cell_failure_recovery {
        output.essential_inline.insert("cell_failure_recovery".into(), recovery);
    }
    if let Some(receipt) = store_commit_failure {
        output
            .essential_inline
            .insert("store_commit".to_string(), receipt);
    }
    if execution_unknown {
        output.essential_inline.insert("cell_execution_state".into(), "unknown".into());
        output.essential_inline.insert("retry_safe".into(), false.into());
    }
    if visible_output_truncated || helper_recovery_selector.is_some() {
        output.essential_inline.insert(
            "cell_output_packet_token_limit".into(),
            packet_token_limit.into(),
        );
        output.essential_inline.insert(
            VISIBLE_OUTPUT_TRUNCATED_KEY.to_string(),
            JsonValue::Bool(true),
        );
        let mut omitted_lines = omitted_lines;
        let recovery_selector = match (omitted_lines.is_empty(), helper_recovery_selector) {
            (false, Some(helper)) if helper["kind"] == "lines" => {
                if let (Some(start), Some(end)) = (helper["start"].as_u64(), helper["end"].as_u64()) {
                    omitted_lines.push((start as usize, end as usize));
                }
                omitted_line_selector(omitted_lines)
            }
            (false, Some(_)) => Some(serde_json::json!({"kind":"json_pointer", "pointer":""})),
            (true, helper) => helper,
            (false, None) => omitted_line_selector(omitted_lines),
        };
        if let Some(selector) = recovery_selector {
            output.essential_inline.insert(
                "cell_output_recovery_selector".into(),
                selector,
            );
        }
    }
    match required_terminal {
        Some(terminal) => fold_nested_required_terminal(output, terminal),
        None => output,
    }
}

type ProjectedPacket = (Vec<FunctionCallOutputContentItem>, bool, Vec<(usize, usize)>);

fn fit_code_mode_controls(
    items: Vec<FunctionCallOutputContentItem>,
    status: Option<&FunctionCallOutputContentItem>,
    output_loss: Option<&FunctionCallOutputContentItem>,
    requested: usize,
    initial_controls: Vec<FunctionCallOutputContentItem>,
    truncate: impl Fn(Vec<FunctionCallOutputContentItem>, usize, usize, Option<usize>) -> ProjectedPacket,
    missing_controls: impl Fn(&[FunctionCallOutputContentItem]) -> Vec<FunctionCallOutputContentItem>,
) -> (ProjectedPacket, Vec<FunctionCallOutputContentItem>) {
    let measure = |body: &[FunctionCallOutputContentItem], controls: &[FunctionCallOutputContentItem]| {
        let text = code_mode_text_content_iter(
            status.into_iter().chain(output_loss).chain(body).chain(controls),
        );
        codex_utils_output_truncation::model_token_count(&text)
    };
    let initial_budget = requested
        .saturating_sub(measure(&[], &initial_controls))
        .saturating_sub(1);
    let candidate = truncate(items.clone(), initial_budget, initial_budget, Some(initial_budget));
    let controls = missing_controls(&candidate.0);
    if measure(&candidate.0, &controls) <= requested {
        return (candidate, controls);
    }
    // A cut can remove a handle or change tokenization at a section join.
    // Refit once using every possible control. If mandatory facts alone
    // exceed the soft budget, omit all discretionary text, not the handles.
    let all_controls = missing_controls(&[]);
    let reserved = measure(&[], &all_controls);
    let budget = requested.saturating_sub(reserved).saturating_sub(1);
    let candidate = truncate(items.clone(), budget, budget, Some(budget));
    let controls = missing_controls(&candidate.0);
    if measure(&candidate.0, &controls) <= requested {
        return (candidate, controls);
    }
    let (mut body, truncated, omitted) = truncate(items, 0, 0, Some(0));
    body.retain(|item| !matches!(item, FunctionCallOutputContentItem::InputText { text } if text.is_empty()));
    ((body, truncated, omitted), all_controls)
}

fn format_script_status(response: &RuntimeResponse) -> String {
    if observation_failed(response) {
        return format!("Cell execution state unknown after host observation failure (cell ID {})", runtime_response_cell_id(response));
    }
    match response {
        RuntimeResponse::Yielded { cell_id, .. } => {
            format!("Script running with cell ID {cell_id}")
        }
        RuntimeResponse::ExplicitYield { cell_id, .. } => {
            format!("Script running with cell ID {cell_id} after explicit yield")
        }
        RuntimeResponse::Terminated { cell_id, .. } => {
            format!("Script terminated with cell ID {cell_id}")
        }
        RuntimeResponse::Result {
            cell_id,
            error_text,
            ..
        } => {
            if error_text.is_none() {
                format!("Script completed with cell ID {cell_id}")
            } else {
                format!("Script failed with cell ID {cell_id}")
            }
        }
    }
}

fn prepend_script_status(
    content_items: &mut Vec<FunctionCallOutputContentItem>,
    status: &str,
    wall_time: Duration,
) {
    let wall_time_seconds = ((wall_time.as_secs_f32()) * 10.0).round() / 10.0;
    let header = format!("{status}\nWall time {wall_time_seconds:.1} seconds\nOutput:\n");
    content_items.insert(0, FunctionCallOutputContentItem::InputText { text: header });
}


/// Internal recovery selector for a truncated cell. `start`/`end` span every
/// omitted line; `ranges` (only with several gaps) lists just the omitted
/// lines, so recovery pages skip the shown lines between gaps (recorded
/// recoveries re-read up to 17% already-shown bytes, audit 2026-10-28).
fn omitted_line_selector(mut ranges: Vec<(usize, usize)>) -> Option<JsonValue> {
    ranges.retain(|(start, end)| start <= end);
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        match merged.last_mut() {
            Some(last) if start <= last.1.saturating_add(1) => last.1 = last.1.max(end),
            _ => merged.push((start, end)),
        }
    }
    let (start, end) = (merged.first()?.0, merged.last()?.1);
    let mut selector = serde_json::json!({"kind":"lines", "start":start, "end":end});
    if merged.len() > 1 {
        selector["ranges"] = serde_json::json!(merged);
    }
    Some(selector)
}

fn truncate_code_mode_result_at_lines(
    items: Vec<FunctionCallOutputContentItem>,
    max_output_tokens: Option<usize>,
    outcome: OutputOutcome,
    hard_limit: usize,
    diagnostic_index: Option<usize>,
    source_lines: Option<(usize, usize)>,
    recovery_whole_limit: Option<usize>,
) -> (
    Vec<FunctionCallOutputContentItem>,
    bool,
    Vec<(usize, usize)>,
) {
    let diagnostic_text = code_mode_text_content(&items);
    let requested_limit =
        max_output_tokens.unwrap_or(codex_code_mode::DEFAULT_MAX_OUTPUT_TOKENS_PER_EXEC_CALL);
    let hard_limit = hard_limit.min(codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL);
    let limits = resolve_output_limits(
        Some(requested_limit),
        outcome,
        None,
        &diagnostic_text,
        hard_limit,
    );
    // Avoid a recovery round trip when retaining the whole packet costs at
    // most one third more than its soft budget. Larger packets still use the
    // original budget, and neither a zero budget nor a hard cap is relaxed.
    // Recovered bytes have already been acquired. Admit a fitting default
    // recovery packet whole, rather than ask the model to fetch its cut again.
    // Inspect only printed output here: unprinted script data costs no extra
    // tokenization. Explicit budgets retain the existing one-third allowance.
    let whole_packet_limit = recovery_whole_limit
        .unwrap_or_else(|| limits.applied_limit.saturating_add(limits.applied_limit / 3))
        .min(hard_limit);
    if diagnostic_index.is_none()
        && items.len() <= 1
        && items
            .iter()
            .all(|item| matches!(item, FunctionCallOutputContentItem::InputText { .. }))
    {
        let (offset, total) = source_lines.unwrap_or((0, diagnostic_text.lines().count()));
        let (truncated, omitted_lines) =
            codex_utils_output_truncation::truncate_model_text_at_lines_with_limits(
                &diagnostic_text,
                limits.applied_limit,
                whole_packet_limit,
                offset,
                total,
                Some("{cell_output_artifact_id}"),
            );
        let omitted = truncated != diagnostic_text;
        // Keep original item boundaries for a fitting packet, including empty
        // items. The zero-budget path retains its existing empty projection.
        if !omitted && limits.applied_limit != 0 {
            return (items, false, Vec::new());
        }
        return (
            vec![FunctionCallOutputContentItem::InputText { text: truncated }],
            omitted,
            omitted_lines.into_iter().collect(),
        );
    }

    if limits.applied_limit != 0
        && codex_utils_output_truncation::model_token_count(&diagnostic_text) <= whole_packet_limit
    {
        return (items, false, Vec::new());
    }
    if let Some(error_index) = diagnostic_index {
        return truncate_code_mode_failure(items, error_index, limits.applied_limit, source_lines);
    }
    truncate_code_mode_text_items(items, limits.applied_limit, source_lines)
}

/// Preserve each registered text result and its position relative to media.
/// Complete small results yield their unused share before large ones truncate.
/// Returns each item's omitted line range separately: lines between two gaps
/// were shown, so recovery must not name them again.
fn truncate_code_mode_text_items(
    items: Vec<FunctionCallOutputContentItem>,
    token_limit: usize,
    source_lines: Option<(usize, usize)>,
) -> (Vec<FunctionCallOutputContentItem>, bool, Vec<(usize, usize)>) {
    let costs = items.iter().enumerate().filter_map(|(index, item)| match item {
        FunctionCallOutputContentItem::InputText { text } => {
            Some((index, codex_utils_output_truncation::model_token_count(text)))
        }
        _ => None,
    }).collect::<Vec<_>>();
    let mut order = costs.clone();
    order.sort_by_key(|(index, cost)| (*cost, *index));
    let mut budgets = vec![0; items.len()];
    let mut remaining = token_limit.saturating_sub(costs.len().saturating_sub(1));
    for (position, (index, cost)) in order.into_iter().enumerate() {
        budgets[index] = cost.min(remaining / (costs.len() - position));
        remaining -= budgets[index];
    }
    let (mut offset, total) = source_lines.unwrap_or_else(|| (0, code_mode_text_content(&items).lines().count()));
    let mut seen_text = false;
    let mut omitted = false;
    let mut omitted_lines: Vec<(usize, usize)> = Vec::new();
    let projected = items.into_iter().enumerate().map(|(index, item)| {
        let FunctionCallOutputContentItem::InputText { text } = item else { return item };
        offset += usize::from(seen_text);
        let (projected, gap) = codex_utils_output_truncation::truncate_model_text_at_lines_with_recovery(
            &text, budgets[index], offset, total, Some("{cell_output_artifact_id}"),
        );
        omitted |= projected != text;
        omitted_lines.extend(gap);
        offset += text.bytes().filter(|byte| *byte == b'\n').count();
        seen_text = true;
        FunctionCallOutputContentItem::InputText { text: projected }
    }).collect();
    (projected, omitted, omitted_lines)
}

fn truncate_code_mode_failure(
    mut items: Vec<FunctionCallOutputContentItem>,
    error_index: usize,
    token_limit: usize,
    source_lines: Option<(usize, usize)>,
) -> (
    Vec<FunctionCallOutputContentItem>,
    bool,
    Vec<(usize, usize)>,
) {
    let FunctionCallOutputContentItem::InputText { text: error_text } = items.remove(error_index)
    else {
        unreachable!("the caller identifies a script-error text item")
    };
    let error_tokens = codex_utils_output_truncation::model_token_count(&error_text);
    let diagnostic_first = error_index == 0;
    let other_text = code_mode_text_content(&items);
    let (offset, total) =
        source_lines.unwrap_or((0, error_text.lines().count() + other_text.lines().count()));
    let error_offset = if diagnostic_first {
        offset
    } else {
        offset + other_text.bytes().filter(|byte| *byte == b'\n').count()
            + usize::from(!items.is_empty())
    };
    let other_offset = if diagnostic_first {
        offset + error_text.bytes().filter(|byte| *byte == b'\n').count()
            + usize::from(!items.is_empty())
    } else {
        offset
    };
    let reserved_error_tokens = error_tokens.min(token_limit);
    let other_policy = TruncationPolicy::Tokens(token_limit.saturating_sub(reserved_error_tokens));
    let (mut projected, mut omitted, other_gaps) = truncate_code_mode_text_items(
        items,
        other_policy.token_budget(),
        Some((other_offset, total)),
    );
    let mut omitted_lines = Vec::new();
    let error_text = if error_tokens <= reserved_error_tokens {
        error_text
    } else {
        omitted = true;
        let (text, gap) = codex_utils_output_truncation::truncate_model_text_at_lines_with_recovery(
            &error_text,
            reserved_error_tokens,
            error_offset,
            total,
            Some("{cell_output_artifact_id}"),
        );
        omitted_lines.extend(gap);
        text
    };
    if diagnostic_first {
        omitted_lines.extend(other_gaps);
    } else {
        omitted_lines.splice(..0, other_gaps);
    }
    if !error_text.is_empty() {
        let index = if diagnostic_first { 0 } else { projected.len() };
        projected.insert(index, FunctionCallOutputContentItem::InputText { text: error_text });
    }
    (projected, omitted, omitted_lines)
}

/// Whether visible text already carries this live handle: in a printed result
/// envelope or an earlier structured receipt. Quoted source/history is not a
/// receipt, and an ID without its current capabilities is insufficient.
fn shows_session_handle(visible: &str, state: &JsonValue) -> bool {
    visible
        .lines()
        .filter_map(|line| serde_json::from_str::<JsonValue>(line).ok())
        .any(|value| {
            let mut pending = vec![&value];
            while let Some(value) = pending.pop() {
                if value.get("session_id") == state.get("session_id")
                    && value["session_capabilities"].is_object()
                    && value.get("session_capabilities") == state.get("session_capabilities")
                    && (value["execution_state"] == "running"
                        || value.get("continuation").is_some_and(|continuation| {
                            !continuation.is_null()
                                && Some(continuation) == state.get("continuation")
                        }))
                {
                    return true;
                }
                match value {
                    JsonValue::Object(fields) => pending.extend(fields.values()),
                    JsonValue::Array(items) => pending.extend(items),
                    _ => {}
                }
            }
            false
        })
}

fn shows_command_recovery(visible: &str, state: &JsonValue) -> bool {
    visible_json_contains(visible, |value| {
        if state.get("recovery_scope").is_some()
            && value.get("recovery_scope") != state.get("recovery_scope")
        {
            return false;
        }
        if let Some(recovery) = state.get("recovery") {
            value.get("recovery") == Some(recovery)
                || (value.get("raw_output_artifact_id") == state.get("raw_output_artifact_id")
                    && recovery.pointer("/arguments/selectors").and_then(JsonValue::as_array)
                        .is_some_and(|selectors| {
                            matches!(selectors.as_slice(), [selector]
                                if value.get("recovery_selector") == Some(selector))
                        }))
        } else {
            state["raw_output_artifact_id"].is_string()
                && (value.get("artifact_id") == state.get("raw_output_artifact_id")
                    || value.get("raw_output_artifact_id") == state.get("raw_output_artifact_id"))
        }
    })
}

fn visible_json_contains(visible: &str, mut matches: impl FnMut(&JsonValue) -> bool) -> bool {
    // Batched envelopes can be nested, but quoted source and logs are data.
    visible
        .lines()
        .filter_map(|line| serde_json::from_str::<JsonValue>(line).ok())
        .any(|value| {
            let mut pending = vec![&value];
            while let Some(value) = pending.pop() {
                if matches(value) {
                    return true;
                }
                match value {
                    JsonValue::Object(fields) => pending.extend(fields.values()),
                    JsonValue::Array(items) => pending.extend(items),
                    _ => {}
                }
            }
            false
        })
}

fn code_mode_text_content(items: &[FunctionCallOutputContentItem]) -> String {
    code_mode_text_content_iter(items.iter())
}

fn code_mode_text_content_iter<'a>(
    items: impl Iterator<Item = &'a FunctionCallOutputContentItem>,
) -> String {
    items
        .filter_map(|item| match item {
            FunctionCallOutputContentItem::InputText { text } => Some(text.as_str()),
            FunctionCallOutputContentItem::InputImage { .. }
            | FunctionCallOutputContentItem::EncryptedContent { .. } => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn retain_failed_dispatch_result(
    exec: &ExecContext,
    cell_id: &CellId,
    packet_ordinal: usize,
    nested_call_id: &str,
    tool_name: &ToolName,
    result: JsonValue,
    message: &str,
) -> Option<futures::future::BoxFuture<'static, ()>> {
    let canonical = codex_tools::CanonicalToolResult::json(result.clone());
    let service = &exec.session.services.code_mode_service;
    let result_bytes = usize::try_from(canonical.exact_bytes).unwrap_or(usize::MAX);
    let failure = &result["tool_failure"];
    let syntax_refusal = failure["code"] == "invalid_syntax"
        && failure["execution_state"] == "not_started"
        && failure["effects"] == "none"
        && failure["details"]["handler_refusal"] == "powershell_syntax";
    // A rejected plan transition already describes the conflict and remedy
    // in its script error. Preserve the exact receipt without echoing it.
    let settled_plan_refusal = tool_name == &ToolName::plain("update_plan")
        && failure["code"] == "failed"
        && failure["execution_state"] == "completed"
        && failure["effects"] == "none"
        && failure["live_operations"].as_array().is_some_and(Vec::is_empty);
    let exact_recovery_for_compact_display = syntax_refusal || settled_plan_refusal;
    let inline = || serde_json::json!({
        "call_id":nested_call_id, "tool_name":tool_name.to_string(),
        "failed":true, "outcome":{"result":result},
    });
    // A compact script error does not carry the exact structured receipt.
    // Use the existing full-result owner rather than substituting the summary
    // for this failure in the recovery directory.
    if !exact_recovery_for_compact_display
        && service.try_record_inline_packet_recovery(cell_id, packet_ordinal, result_bytes, inline)
    {
        return None;
    }
    let id = crate::tools::command_output_artifact::ToolOutputArtifactId::new();
    let owner = crate::tools::command_output_artifact::reserve_canonical_retention(
        &exec.turn.config.codex_home, &exec.session.thread_id.to_string(), id,
    );
    let bytes = canonical.exact_bytes;
    service.record_packet_recovery(cell_id, packet_ordinal, serde_json::json!({
        "call_id":nested_call_id, "tool_name":tool_name.to_string(), "failed":true,
        "outcome":{"artifact_id":id.to_string(), "canonical_retention":"pending", "retry_safe":false,
            "recovery":{"tool":"read_tool_output", "arguments":{"artifact_id":id.to_string(),
                "selectors":[{"kind":"bytes", "start":0, "end":bytes}]}}}
    }));
    let cell_id = cell_id.clone();
    let nested_call_id = nested_call_id.to_owned();
    let tool_name = tool_name.to_string();
    let (retained_output, output_truncated, _) = bounded_failed_nested_text(message);
    let retention_exec = exec.clone();
    let retention_cell = cell_id.clone();
    let retention = async move {
        let artifact = crate::tools::command_output_artifact::create_canonical_output_artifact_with_id(
            &retention_exec.turn.config.codex_home, &retention_exec.session.thread_id.to_string(),
            &canonical, id,
        ).await;
        owner.settle(&artifact);
        let outcome = if artifact.complete && let Some(id) = artifact.artifact_id() {
            retention_exec.session.register_tool_artifact_origin(
                id.clone(), nested_call_id.clone(), canonical.exact_bytes, canonical.sha256.clone(),
            ).await;
            serde_json::json!({"artifact_id":id, "canonical_sha256":canonical.sha256,
                "canonical_bytes":canonical.exact_bytes, "recovery":{"tool":"read_tool_output",
                    "arguments":{"artifact_id":id, "selectors":[{"kind":"bytes", "start":0,
                        "end":canonical.exact_bytes}]}}})
        } else if exact_recovery_for_compact_display
            && retention_exec.session.services.code_mode_service.try_record_inline_packet_recovery(
                &retention_cell, packet_ordinal, result_bytes,
                || serde_json::json!({"call_id":nested_call_id, "tool_name":tool_name,
                    "failed":true, "outcome":{"result":result}}),
            )
        {
            return;
        } else {
            serde_json::json!({"output":retained_output, "output_truncated":output_truncated,
                "recovery_available":!output_truncated,
                "notice":"Canonical retention failed; do not replay effects."})
        };
        let settlement = serde_json::json!({"call_id":nested_call_id, "tool_name":tool_name,
            "failed":true, "outcome":outcome});
        if !retention_exec.session.services.code_mode_service.record_packet_recovery(
            &retention_cell, packet_ordinal, settlement.clone(),
        ) {
            retention_exec.session.send_event(&retention_exec.turn,
                codex_protocol::protocol::EventMsg::Warning(codex_protocol::protocol::WarningEvent {
                    message: format!("Settled retained result for closed Code Mode cell {retention_cell}: {settlement}. Do not replay effects."),
                })).await;
        }
    };
    Some(retention.boxed())
}

async fn call_nested_tool(
    exec: ExecContext,
    tool_runtime: ToolCallRuntime,
    invocation: CodeModeNestedToolCall,
    cancellation: NestedCancellation,
) -> Result<JsonValue, FunctionCallError> {
    let cancellation_token = cancellation.token().clone();
    let request_started_at = std::time::Instant::now();
    let CodeModeNestedToolCall {
        cell_id,
        parent_tool_call_id,
        runtime_tool_call_id,
        causal_predecessors,
        tool_name,
        tool_kind,
        input,
        nested_deadline,
        buffered_output_bytes: _,
    } = invocation;
    let nested_call_id = format!(
        "{PUBLIC_TOOL_NAME}-{}-{runtime_tool_call_id}",
        cell_id.as_str()
    );
    let packet_ordinal = exec
        .session
        .services
        .code_mode_service
        .admit_packet_call(
            &cell_id,
            nested_call_id
                .len()
                .saturating_add(tool_name.to_string().len())
                .saturating_add(parent_tool_call_id.as_ref().map_or(0, String::len))
                .saturating_add(cell_id.as_str().len())
                .saturating_add(runtime_tool_call_id.len()),
        )
        .map_err(|message| FunctionCallError::structured(
            codex_protocol::tool_failure::ToolFailure::no_effects(
                codex_protocol::tool_failure::ToolFailureCode::Failed, message,
            ),
        ))?;
    let dispatch_state = Arc::new(crate::tools::context::ToolDispatchState::new());
    // Hooks may perform effects independently of the selected handler. Only
    // registered native file/artifact reads qualify before a result exists.
    use codex_protocol::protocol::HookEventName;
    let no_dispatch_hooks = !exec.session.hooks().has_handler_for(HookEventName::PreToolUse)
        && !exec.session.hooks().has_handler_for(HookEventName::PostToolUse);
    let native_read_without_hooks =
        no_dispatch_hooks && tool_runtime.is_native_file_read(&tool_name);
    exec.session
        .services
        .code_mode_service
        .record_packet_call_identity(
            &cell_id,
            packet_ordinal,
            &nested_call_id,
            &tool_name.to_string(),
            parent_tool_call_id.as_deref(),
            &runtime_tool_call_id,
            Arc::clone(&dispatch_state),
            native_read_without_hooks,
        );
    if is_exec_tool_name(&tool_name) {
        let message = format!("{PUBLIC_TOOL_NAME} cannot invoke itself");
        if let Some(previous) = operation_evidence::publish_rejection(
            &exec, &cell_id, &nested_call_id, parent_tool_call_id.as_deref(), &runtime_tool_call_id,
            &tool_name, tool_kind, None, &message, request_started_at.elapsed(), None,
        ) {
            tokio::select! {
                biased;
                _ = previous => {}
                _ = cancellation.token().cancelled() => {}
            }
        }
        exec.session
            .services
            .code_mode_service
            .complete_packet_call(
                &cell_id,
                packet_ordinal,
                true,
                Vec::new(),
                None,
                Some((RequiredToolTerminalCause::Failure, message.clone())),
            );
        return Err(FunctionCallError::RespondToModel(message));
    }
    // The first poll runs under the user-intent fence (invoke_with_user_intent)
    // so packet admission is ordered against steering. Payload construction,
    // patch scanning and clones are proportional to the input (up to the 8 MiB
    // runtime cap) and have no effects; run them after the fence is released.
    // Handler entry re-checks the fence before any effect.
    tokio::task::yield_now().await;

    let payload = match build_nested_tool_payload(tool_kind, &tool_name, input) {
        Ok(payload) => payload,
        Err(error) => {
            let failure = FunctionCallError::RespondToModel(error.clone());
            exec.turn.turn_timing_state.record_native_nested_result(
                &nested_call_id, cell_id.as_str(), &runtime_tool_call_id,
                parent_tool_call_id.as_deref(), failure.model_message().len(),
            );
            let retention = retain_failed_dispatch_result(&exec, &cell_id, packet_ordinal, &nested_call_id,
                &tool_name, serde_json::json!({"tool_failure":failure.failure(),
                    "payload_authority":"requested"}), &error);
            if let Some(previous) = operation_evidence::publish_rejection(
                &exec, &cell_id, &nested_call_id, parent_tool_call_id.as_deref(), &runtime_tool_call_id,
                &tool_name, tool_kind, None, &error, request_started_at.elapsed(), retention,
            ) {
                tokio::select! {
                    biased;
                    _ = previous => {}
                    _ = cancellation.token().cancelled() => {}
                }
            }
            let (retained_output, output_truncated, _) = bounded_failed_nested_text(&error);
            tool_runtime
                .record_code_mode_failure(
                    cell_id.as_str(),
                    &nested_call_id,
                    &tool_name,
                    None,
                    None,
                    &error,
                    None,
                )
                .await;
            exec.session
                .services
                .code_mode_service
                .complete_packet_call(
                    &cell_id,
                    packet_ordinal,
                    true,
                    Vec::new(),
                    Some(CodeModeNestedResultEvidence {
                        failed: true,
                        command_state: None,
                        output_fingerprints: Vec::new(),
                        printed_read_projection: None,
                        failure_identity: None,
                        delivery_observation: None,
                        ordinal: packet_ordinal,
                        call_id: nested_call_id,
                        parent_call_id: parent_tool_call_id,
                        parent_cell_id: cell_id.to_string(),
                        runtime_tool_call_id,
                        tool_name: tool_name.to_string(),
                        output: retained_output,
                        output_truncated,
                    }),
                    None,
                );
            return Err(FunctionCallError::RespondToModel(error));
        }
    };
    if let Some(message) = wrapped_patch_rejection(
        &tool_name,
        &payload,
        tool_runtime.has_registered_tool(&ToolName::plain("apply_patch")),
    ) {
        if let Some(previous) = operation_evidence::publish_rejection(
            &exec, &cell_id, &nested_call_id, parent_tool_call_id.as_deref(), &runtime_tool_call_id,
            &tool_name, tool_kind, Some(&payload), &message, request_started_at.elapsed(), None,
        ) {
            tokio::select! {
                biased;
                _ = previous => {}
                _ = cancellation.token().cancelled() => {}
            }
        }
        tool_runtime
            .record_code_mode_failure(
                cell_id.as_str(),
                &nested_call_id,
                &tool_name,
                Some(&payload),
                None,
                &message,
                None,
            )
            .await;
        exec.session
            .services
            .code_mode_service
            .complete_packet_call(
                &cell_id,
                packet_ordinal,
                true,
                Vec::new(),
                None,
                // No effect was dispatched. A caught routing error can be
                // repaired by the native tool; uncaught errors still fail JS.
                None,
            );
        return Err(FunctionCallError::RespondToModel(message));
    }

    exec.turn.turn_timing_state.record_nested_dependencies(cell_id.as_str(),
        &runtime_tool_call_id, parent_tool_call_id.as_deref(), causal_predecessors);
    let call = ToolCall {
        tool_name: tool_name.clone(),
        call_id: nested_call_id.clone(),
        payload: payload.clone(),
    };
    // Keep result/evidence adapters on the selected original owner too.
    // Malformed groups still enter the normal failure/packet-settlement path.
    let call = tool_runtime.resolve_tool_call(call.clone()).unwrap_or(call);
    let tool_name = call.tool_name.clone();
    let payload = call.payload.clone();
    let native_read_without_hooks =
        native_read_without_hooks && tool_runtime.is_native_file_read(&tool_name);
    // Filled by dispatch only after workspace admission, including any edits
    // that finish while this nested call waits for its lease.
    let admitted_revision = Arc::new(std::sync::Mutex::new(None));

    let dispatch_started_at = std::time::Instant::now();
    let result = tool_runtime
        .clone()
        .handle_tool_call_with_admitted_revision(
            call,
            ToolCallSource::CodeMode {
                cell_id: cell_id.to_string(),
                parent_call_id: parent_tool_call_id.clone(),
                runtime_tool_call_id: runtime_tool_call_id.clone(),
                nested_deadline,
                // Whoever stops this call records why before signalling; the
                // aborted-result formatter reads it rather than assuming the
                // user interrupted.
                cancellation_cause: Some(cancellation.cause_cell()),
            },
            cancellation_token,
            Some(Arc::clone(&admitted_revision)),
            None,
            Arc::clone(&dispatch_state),
        )
        .await;
    let mut result = match result {
        Ok(result) => result,
        Err(error) => {
            use codex_protocol::tool_failure::{ToolEffectsState, ToolExecutionState};
            let owner_failure = error.failure();
            let settled_without_effects = no_dispatch_hooks
                && owner_failure.live_operations.is_empty()
                && ((native_read_without_hooks && owner_failure.effects != ToolEffectsState::Reported)
                    || (owner_failure.effects == ToolEffectsState::None
                        && matches!(owner_failure.execution_state, ToolExecutionState::Completed | ToolExecutionState::NotStarted)));
            let message = owner_failure.model_message();
            // The error channel uses this serialized failure envelope, not
            // the recovery-only result with its payload-authority metadata.
            exec.turn.turn_timing_state.record_native_nested_result(
                &nested_call_id, cell_id.as_str(), &runtime_tool_call_id,
                parent_tool_call_id.as_deref(), message.len(),
            );
            // No post-hook payload was returned on this path. Name the
            // attempted payload as such instead of asserting it executed.
            let failure_result = serde_json::json!({
                "tool_failure": owner_failure, "payload_authority": "requested",
            });
            let retention = retain_failed_dispatch_result(&exec, &cell_id, packet_ordinal, &nested_call_id,
                &tool_name, failure_result.clone(), &message);
            let previous = operation_evidence::publish(
                &exec,
                &cell_id,
                &nested_call_id,
                parent_tool_call_id.as_deref(),
                &runtime_tool_call_id,
                &tool_name,
                &payload,
                &failure_result,
                true,
                dispatch_started_at.elapsed(),
                None,
                retention,
            );
            if let Some(previous) = previous {
                tokio::select! {
                    biased;
                    _ = previous => {}
                    _ = cancellation.token().cancelled() => {}
                }
            }
            let (retained_output, output_truncated, _) = bounded_failed_nested_text(&message);
            let failure_identity = nested_failure_delivery_identity(&error, message.len());
            let terminal_cause = required_tool_error_terminal_cause(&error);
            // The attempted payload is authoritative when no pre-tool hook
            // could replace it. Retain that action for repeated-failure
            // detection; hook-rewritten failures still have unknown arguments.
            let failure_payload = (!exec.session.hooks().has_handler_for(
                codex_protocol::protocol::HookEventName::PreToolUse,
            )).then_some(&payload);
            tool_runtime
                .record_code_mode_failure(
                    cell_id.as_str(),
                    &nested_call_id,
                    &tool_name,
                    failure_payload,
                    dispatch_state.error_settlement(),
                    &message,
                    Some(&owner_failure),
                )
                .await;
            exec.session
                .services
                .code_mode_service
                .complete_packet_call(
                    &cell_id,
                    packet_ordinal,
                    settled_without_effects,
                    Vec::new(),
                    Some(CodeModeNestedResultEvidence {
                        failed: true,
                        command_state: None,
                        output_fingerprints: Vec::new(),
                        printed_read_projection: None,
                        failure_identity,
                        delivery_observation: no_dispatch_hooks
                            .then(|| cancelled_passive_delivery_wait(&tool_name, &payload, &owner_failure))
                            .flatten(),
                        ordinal: packet_ordinal,
                        call_id: nested_call_id,
                        parent_call_id: parent_tool_call_id,
                        parent_cell_id: cell_id.to_string(),
                        runtime_tool_call_id,
                        tool_name: tool_name.to_string(),
                        output: retained_output,
                        output_truncated,
                    }),
                    terminal_cause.map(|cause| (cause, message)),
                );
            return Err(error);
        }
    };
    // Dispatch applies pre-tool hooks. All settled evidence must describe the
    // invocation the owner actually executed, not the pre-hook request.
    let payload = result.payload.clone();
    let outcome_context = result.outcome_context();
    let mut signal = result.sampling_request_signal();
    if let Some(revision) = *admitted_revision
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
    {
        signal.get_or_insert_with(|| serde_json::json!({}))["validation_mutation_revision"] =
            serde_json::json!(revision);
    }
    let canonical_artifact_required = result.requires_canonical_artifact();
    let retained_artifact = result.canonical_delivery_artifact();
    let delivery_artifact = canonical_artifact_required
        .then(|| retained_artifact.clone())
        .flatten();
    let receipts = result.intrinsic_deterministic_continuation_receipts();
    let source_dependencies = result.source_dependencies.clone();
    if let Some(continuation) = result.owner_drained_continuation() {
        exec.turn
            .turn_timing_state
            .record_owner_drained_continuation();
        exec.session
            .services
            .code_mode_service
            .record_owner_drained_continuation(&cell_id, continuation);
    }
    let post_tool_use_feedback = result.take_code_mode_feedback();
    let failure_is_error = result.code_mode_failure_is_error();
    // Aborted reads may still carry an unresolved handler settlement. That is
    // missing evidence, not an unfinished external effect.
    let native_read_without_effects = native_read_without_hooks
        && result.result.tool_failure().is_none_or(|failure| {
            failure.live_operations.is_empty()
                && failure.effects != codex_protocol::tool_failure::ToolEffectsState::Reported
        });
    // Earlier prints must not erase a later command's JavaScript result. The
    // outer projection bounds and retains the combined printed output; shrinking
    // the tool result here can discard small, unspilled output before it reaches
    // that boundary. Keep the cell-sized per-result cap and envelope reserve.
    let budget = exec
        .session
        .services
        .code_mode_service
        .output_budget(cell_id.as_str())
        .unwrap_or(codex_code_mode::DEFAULT_MAX_OUTPUT_TOKENS_PER_EXEC_CALL)
        .min(codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL)
        * 4
        / 5;

    let (mut result_value, operation_history) = result.code_mode_result_with_budget(budget);
    if tool_name == ToolName::plain("tool_search") {
        annotate_search_execution_routes(&mut result_value, exec.turn.config.code_mode.excluded_tool_namespaces.iter());
    }
    tracing::info!(event.name = "codex.code_mode_nested_tool.semantic_result",
        turn_id = %exec.turn.sub_id, runtime_cell_id = %cell_id,
        runtime_tool_call_id = %runtime_tool_call_id,
        parent_tool_call_id = ?parent_tool_call_id,
        tool_name = %tool_name,
        semantic_outcome = ?outcome_context.outcome,
        exit_code = result_value.get("exit_code").and_then(JsonValue::as_i64),
        "owning tool classified nested result independently of transport completion");
    let recovery = exec
        .session
        .services
        .code_mode_service
        .record_delivery_evidence(
            &cell_id,
            &tool_name,
            canonical_artifact_required,
            delivery_artifact,
            signal.as_ref(),
            &result_value,
        );
    if let Some(recovery) = recovery {
        // Keep the native representation while exposing the retained recovery
        // route to JavaScript, not only to the later model-facing projection.
        if let Some(fields) = result_value.as_object_mut() {
            fields.insert("canonical_recovery".to_string(), recovery);
        } else if let Some(text) = result_value.as_str() {
            if let Ok(JsonValue::Object(mut fields)) = serde_json::from_str::<JsonValue>(text) {
                fields.insert("canonical_recovery".to_string(), recovery);
                result_value = JsonValue::String(JsonValue::Object(fields).to_string());
            } else {
                result_value = JsonValue::String(format!(
                    "{text}\n{}",
                    serde_json::json!({"canonical_recovery": recovery})
                ));
            }
        }
    }
    // Registry history is not part of the producer's canonical artifact.
    // Compare the delivered producer value before adding this wrapper.
    let producer_result =
        (operation_history.is_some() && result_value.is_object()).then(|| result_value.clone());
    if let Some(history) = operation_history
        && let Some(fields) = result_value.as_object_mut()
    {
        fields.entry("operation_history").or_insert(history);
    }
    if (tool_name == ToolName::plain("exec_command") || tool_name == ToolName::plain("write_stdin"))
        && result_value.get("output_reduced") == Some(&JsonValue::Bool(true))
    {
        exec.turn
            .turn_timing_state
            .record_nested_tool_output_reduction();
    }
    // A failed nested result carries its remediation at the end of the
    // message, so bound it from both ends; a successful one keeps the existing
    // head-only bound. The byte budget is the same either way.
    let nested_failed = !matches!(
        outcome_context.outcome,
        ToolOutputOutcome::Success | ToolOutputOutcome::Yielded
    );
    let (retained_output, output_truncated, result_bytes) = if nested_failed {
        bounded_failed_nested_json(&result_value)
    } else {
        bounded_serialized_json(&result_value)
    };
    // The raw value is still the programmatic packet and its byte count is
    // still used for transport and custody. A fallback delivered to the
    // model must not expose a prefix of the raw MCP resource body.
    let (retained_output, output_truncated) = if result_value.get("mcp_resource_preview").is_some()
        && let Some(preview) = codex_code_mode::model_visible_tool_result(&tool_name, &result_value)
    {
        let (output, _, _) = if nested_failed {
            bounded_failed_nested_json(&preview)
        } else {
            bounded_serialized_json(&preview)
        };
        // A preview is not exact recovery even when it fits in the excerpt.
        (output, true)
    } else {
        (retained_output, output_truncated)
    };
    exec.turn.turn_timing_state.record_native_nested_result(
        &nested_call_id, cell_id.as_str(), &runtime_tool_call_id,
        parent_tool_call_id.as_deref(), result_bytes,
    );
    // Source evidence may outlive the packet; retain its independent pin when
    // it cannot use a compact native read receipt or a small inline observation.
    let compact_source_read =
        tool_name == ToolName::plain("read_file") && result_value["source_sha256"].is_string();
    let needs_source_pin = parent_tool_call_id.is_some()
        && source_dependencies
            .as_ref()
            .is_some_and(|dependencies| !dependencies.is_empty())
        && result_bytes > 4_096
        && !compact_source_read;
    let mut recovery_artifact = retained_artifact;
    let inline_recovery = recovery_artifact.is_none() && !needs_source_pin
        && exec.session.services.code_mode_service.try_record_inline_packet_recovery(
            &cell_id, packet_ordinal, result_bytes, || serde_json::json!({
                "call_id":nested_call_id, "tool_name":tool_name.to_string(),
                "failed":!matches!(outcome_context.outcome, ToolOutputOutcome::Success | ToolOutputOutcome::Yielded),
                "outcome":{"result":result_value},
            }),
        );
    let defer_retention = recovery_artifact.is_none() && !inline_recovery;
    // Publish the capability before handing storage to an independent owner.
    // It remains usable after the runtime cell and packet state are retired.
    let retention_id = defer_retention.then(crate::tools::command_output_artifact::ToolOutputArtifactId::new);
    // Only the exact post-wrapper JSON persisted by this call may be shared
    // with the operation archive. Producer artifacts may contain a different
    // projection or raw stdout despite being valid script recovery sources.
    let exact_operation_result: Option<operation_evidence::ExactResultArtifact> =
        (defer_retention && !nested_failed
            && result_bytes >= operation_evidence::MAX_INLINE_RECEIPT_BYTES)
            .then(|| Arc::new(std::sync::OnceLock::new()));
    let retention_owner = retention_id.map(|id| {
        crate::tools::command_output_artifact::reserve_canonical_retention(
            &exec.turn.config.codex_home, &exec.session.thread_id.to_string(), id,
        )
    });
    // Reserve a transport-safe representation before the remote bridge tries
    // encoding. Raw result bytes remain canonical; transport never reruns the
    // producer or converts its completed success into a frame-size failure.
    let large_result_receipt = (result_bytes > 32 * 1024 * 1024).then(|| {
        let artifact = recovery_artifact.as_ref().map(|(id, sha256, bytes)| serde_json::json!({
            "artifact_id":id, "canonical_sha256":sha256,"canonical_bytes":bytes,
            "canonical_retention":"complete",
            "recovery":{"tool":"read_tool_output","arguments":{"artifact_id":id,
                "selectors":[{"kind":"bytes","start":0,"end":bytes}]}}
        })).unwrap_or_else(|| serde_json::json!({
            "artifact_id":retention_id.map(|id| id.to_string()), "canonical_bytes":result_bytes,
            "canonical_retention":"pending", "retry_safe":false,
            "recovery":{"tool":"read_tool_output","arguments":{"artifact_id":retention_id.map(|id| id.to_string()),
                "selectors":[{"kind":"bytes","start":0,"end":result_bytes}]}}
        }));
        serde_json::json!({"result_retained":true,"call_id":nested_call_id,
            "completed":outcome_context.outcome == ToolOutputOutcome::Success,
            "failed":nested_failed, "outcome":artifact,
            "notice":"The raw result is retained, not inline. Recover it with bounded read_tool_output selections; do not replay the tool."})
    });
    if let Some(id) = retention_id {
        exec.session.services.code_mode_service.record_packet_recovery(&cell_id, packet_ordinal,
            serde_json::json!({"call_id":nested_call_id,"tool_name":tool_name.to_string(),
                "outcome":{"artifact_id":id.to_string(),"canonical_retention":"pending",
                    "retry_safe":false,"recovery":{"tool":"read_tool_output","arguments":{
                        "artifact_id":id.to_string(),"selectors":[{"kind":"bytes","start":0,"end":result_bytes}]}}}}));
    }
    let has_source_dependencies = source_dependencies
        .as_ref()
        .is_some_and(|dependencies| !dependencies.is_empty());
    let retention = (!inline_recovery || (parent_tool_call_id.is_some() && has_source_dependencies)).then(|| {
        let exec = exec.clone();
        let cell_id = cell_id.clone();
        let nested_call_id = nested_call_id.clone();
        let parent_tool_call_id = parent_tool_call_id.clone();
        let tool_name = tool_name.clone();
        let result_value = result_value.clone();
        let retained_output = retained_output.clone();
        let exact_operation_result = exact_operation_result.clone();
        let failed = !matches!(
            outcome_context.outcome,
            ToolOutputOutcome::Success | ToolOutputOutcome::Yielded
        );
        async move {
            if let Some(id) = retention_id {
                let canonical = codex_tools::CanonicalToolResult::json(result_value.clone());
                let artifact =
                    crate::tools::command_output_artifact::create_canonical_output_artifact_with_id(
                        &exec.turn.config.codex_home,
                        &exec.session.thread_id.to_string(),
                        &canonical,
                        id,
                    )
                    .await;
                if let Some(owner) = retention_owner {
                    owner.settle(&artifact);
                }
                if artifact.complete
                    && let Some(id) = artifact.artifact_id()
                {
                    exec.session
                        .register_tool_artifact_origin(
                            id.clone(),
                            nested_call_id.clone(),
                            canonical.exact_bytes,
                            canonical.sha256.clone(),
                        )
                        .await;
                    let exact = (id, canonical.sha256, canonical.exact_bytes);
                    if let Some(slot) = exact_operation_result {
                        let _ = slot.set(exact.clone());
                    }
                    recovery_artifact = Some(exact);
                }
            }
            if !inline_recovery {
                let recovery = if let Some((id, sha256, bytes)) = &recovery_artifact {
                    serde_json::json!({
                        "artifact_id": id, "canonical_sha256": sha256, "canonical_bytes": bytes,
                        "recovery": {"tool":"read_tool_output", "arguments": {
                            "artifact_id":id, "selectors":[{"kind":"bytes","start":0,"end":bytes}]
                        }},
                    })
                } else {
                    serde_json::json!({"output": retained_output, "output_truncated":output_truncated,
                        "recovery_available":!output_truncated,
                        "notice":"Canonical retention failed; do not replay effects."})
                };
                let settlement = serde_json::json!({"call_id":nested_call_id,"tool_name":tool_name.to_string(),
                        "failed":failed,
                        "outcome":recovery});
                let delivered = exec.session.services.code_mode_service.record_packet_recovery(
                    &cell_id, packet_ordinal, settlement.clone());
                if !delivered {
                    // Do not recreate a closed runtime cell. The already-issued
                    // artifact id resolves successful storage; failures get an
                    // explicit terminal settlement rather than permanent pending.
                    exec.session.send_event(&exec.turn,
                        codex_protocol::protocol::EventMsg::Warning(codex_protocol::protocol::WarningEvent {
                            message: format!("Settled retained result for closed Code Mode cell {cell_id}: {settlement}. Do not replay effects."),
                        })).await;
                }
            }
            if let Some(parent_call_id) = parent_tool_call_id.as_ref()
                && has_source_dependencies
            {
                let evidence_output = if result_bytes <= 4_096 {
                    Some(result_value.to_string())
                } else if compact_source_read {
                    Some(crate::tool_history::compact_read_evidence(&result_value).to_string())
                } else {
                    recovery_artifact.as_ref().map(|(id, _, bytes)| serde_json::json!({
                        "artifact_id":id, "historical_source":true, "recovery_tool":"read_tool_output",
                        "selectors":[{"kind":"bytes","start":0,"end":bytes}],
                    }).to_string())
                };
                if let Some(output) = evidence_output {
                    exec.session
                        .register_code_mode_nested_evidence(
                            parent_call_id.clone(),
                            nested_call_id.clone(),
                            output,
                        )
                        .await;
                }
            }
        }
    });
    let preceding = if defer_retention {
        retention.map(|retention| retention.boxed())
    } else {
        if let Some(retention) = retention {
            retention.await;
        }
        None
    };
    let previous_publication = operation_evidence::publish(
        &exec,
        &cell_id,
        &nested_call_id,
        parent_tool_call_id.as_deref(),
        &runtime_tool_call_id,
        &tool_name,
        &payload,
        &result_value,
        nested_failed,
        dispatch_started_at.elapsed(),
        exact_operation_result,
        preceding,
    );
    if let Some(previous) = previous_publication {
        tokio::select! {
            biased;
            _ = previous => {}
            _ = cancellation.token().cancelled() => {}
        }
    }
    let script_result = large_result_receipt.unwrap_or_else(|| {
        script_visible_nested_result(
            &tool_name,
            result_value.clone(),
            &nested_call_id,
            packet_ordinal,
        )
    });
    let (retained_output, preview_truncated, overflow_controls) =
        retained_nested_output(&tool_name, &result_value, retained_output);
    let nested_result = CodeModeNestedResultEvidence {
        failed: !matches!(
            outcome_context.outcome,
            codex_tools::ToolOutputOutcome::Success | codex_tools::ToolOutputOutcome::Yielded
        ),
        command_state: nested_command_state(
            tool_runtime.command_semantic_name(&tool_name).as_ref(),
            &nested_call_id,
            &payload,
            &result_value,
        ),
        output_fingerprints: nested_output_fingerprints(&tool_name, &result_value),
        printed_read_projection: (!nested_failed
            && tool_name.namespace.is_none()
            && matches!(tool_name.name.as_str(), "read_file" | "read_tool_output")
            && script_result["results"].as_array().is_some_and(|rows| rows.iter().any(|row|
                row["selector"]["kind"] == "section" && row["selector"]["id"] == "outline")))
            .then(|| codex_code_mode::printed_tool_result(&tool_name, &script_result))
            .flatten()
            .map(|projection| projection.to_string()),
        failure_identity: None,
        delivery_observation: (no_dispatch_hooks && !nested_failed
            && !cancellation.token().is_cancelled())
            .then(|| collected_delivery_streams(&tool_name, &payload, &script_result))
            .flatten(),
        ordinal: packet_ordinal,
        call_id: nested_call_id.clone(),
        parent_call_id: parent_tool_call_id,
        parent_cell_id: cell_id.to_string(),
        runtime_tool_call_id,
        tool_name: tool_name.to_string(),
        output: retained_output,
        output_truncated: output_truncated || preview_truncated,
    };
    let post_context_failure = signal
        .as_ref()
        .and_then(|signal| signal.get("post_tool_context_error").or_else(|| signal.get("required_accounting_error")))
        .and_then(JsonValue::as_str)
        .map(|message| (RequiredToolTerminalCause::Failure, message.to_string()));
    let required_terminal = post_context_failure.or_else(|| {
        required_nested_tool_terminal_cause(outcome_context, signal.as_ref())
            .filter(|cause| failure_is_error || matches!(cause, RequiredToolTerminalCause::Blocked))
            .map(|cause| {
                let label = match cause {
                    RequiredToolTerminalCause::Blocked => "blocked",
                    RequiredToolTerminalCause::Failure => "failed",
                };
                (
                    cause,
                    format!("required nested tool `{}` {label}", tool_name.name),
                )
            })
    });
    if cancellation.token().is_cancelled() {
        // The script's wait for this call ended first (wrapper deadline, cell
        // end or termination), so it observed only an error. Keep the owner's
        // settled outcome model-visible even when the script completes.
        let mut settlement = serde_json::json!({"unobserved_nested_settlement": {
            "call_id": nested_result.call_id,
            "tool_name": nested_result.tool_name,
            "failed": nested_result.failed,
            "output": nested_result.output,
            "output_truncated": nested_result.output_truncated,
            "retry_safe": false,
            "notice": "The script's wait for this call was cancelled, so it saw only an error. This is the owner's settled outcome: inspect it before retrying, and do not replay effects it reports.",
        }});
        if let Some(controls) = overflow_controls {
            settlement["unobserved_nested_settlement"]["controls"] = controls;
        }
        exec.session
            .services
            .code_mode_service
            .record_unobserved_settlement(&cell_id, settlement);
    }
    exec.session
        .services
        .code_mode_service
        .complete_packet_call(
            &cell_id,
            packet_ordinal,
            native_read_without_effects,
            post_tool_use_feedback,
            Some(nested_result),
            required_terminal,
        );

    tool_runtime.record_code_mode_result(
        &nested_call_id,
        CodeModeToolResult {
            cell_id: cell_id.as_str(),
            tool_name: &tool_name,
            payload: &payload,
            source_dependencies,
            outcome_context,
            signal: signal.as_ref(),
            result: producer_result.as_ref().unwrap_or(&result_value),
            settlement: dispatch_state.result_settlement(),
            canonical_artifact_required,
        },
        &receipts,
    );

    if failure_is_error
        && matches!(
            outcome_context.outcome,
            ToolOutputOutcome::Failure | ToolOutputOutcome::TimedOut
        )
    {
        let failure = result_value.get("tool_failure")
            .and_then(|value| serde_json::from_value(value.clone()).ok())
            .unwrap_or_else(|| {
                let mut failure = codex_protocol::tool_failure::ToolFailure::new(
                    codex_protocol::tool_failure::ToolFailureCode::Failed,
                    format!("tool `{tool_name}` returned a failed result"),
                );
                failure.execution_state = codex_protocol::tool_failure::ToolExecutionState::Completed;
                failure.details = Some(script_result);
                failure
            });
        return Err(FunctionCallError::structured(failure));
    }
    // This value is consumed by JavaScript, not rendered directly to the model.
    // Preserve the owning tool's structured contract so a cell can inspect
    // process completion, recover omitted output, and use patch change metadata
    // without returning to the model for another decision.
    Ok(script_result)
}

fn annotate_search_execution_routes<'a>(
    result: &mut JsonValue,
    excluded: impl Iterator<Item = &'a String>,
) {
    let excluded = excluded
        .map(String::as_str)
        .collect::<std::collections::HashSet<_>>();
    let mut direct = std::collections::BTreeSet::new();
    if let Some(tools) = result["tools"].as_array() {
        for tool in tools {
            if let Some(namespace) =
                tool["name"].as_str().filter(|name| excluded.contains(name))
                && let Some(members) = tool["tools"].as_array()
            {
                for member in members {
                    if let Some(name) = member["name"].as_str() {
                        direct.insert(format!("{namespace}.{name}"));
                    }
                }
            }
        }
    }
    if let Some(names) = result["activated_omitted_tools"].as_array() {
        for name in names.iter().filter_map(JsonValue::as_str) {
            if name
                .split_once('.')
                .is_some_and(|(namespace, _)| excluded.contains(namespace))
            {
                direct.insert(name.to_string());
            }
        }
    }
    if !direct.is_empty() {
        result["direct_only_tools"] = serde_json::json!(direct);
        result["direct_only_guidance"] = serde_json::json!(
            "These tools were activated for the next direct model interface. They are excluded from this cell's immutable catalog: do not use resolve_tool for these names. End the cell and invoke their advertised direct schemas."
        );
    }
}

/// Remove nondeterministic diagnostics, not lifecycle or recovery controls.
/// The unprojected result has already been retained for session diagnostics.
fn script_visible_nested_result(
    tool: &ToolName,
    mut value: JsonValue,
    call_id: &str,
    position: usize,
) -> JsonValue {
    if tool.namespace.is_none()
        && matches!(tool.name.as_str(), "exec_command" | "write_stdin")
        && let Some(object) = value.as_object_mut()
    {
        for key in [
            "wall_time_seconds",
            "original_token_count",
            "original_token_count_is_approximate",
        ] {
            object.remove(key);
        }
        if object.contains_key("chunk_id") {
            let mut hash = Sha256::new();
            hash.update(b"command-chunk-v1\0");
            hash.update((call_id.len() as u64).to_be_bytes());
            hash.update(call_id.as_bytes());
            hash.update((position as u64).to_be_bytes());
            object.insert("chunk_id".to_string(), hex::encode(hash.finalize()).into());
        }
    }
    value
}

/// Retained evidence of a completed nested call: a command's exit code and
/// output, otherwise the bounded result JSON.
fn retained_nested_output(
    tool_name: &ToolName,
    result_value: &JsonValue,
    retained_json: String,
) -> (String, bool, Option<JsonValue>) {
    let failure = &result_value["tool_failure"];
    let failure_reference = failure.pointer("/details/output_reference")
        .filter(|reference| reference.is_object());
    let command_text = (tool_name.namespace.is_none()
        && matches!(tool_name.name.as_str(), "exec_command" | "write_stdin"))
        .then(|| result_value["output"].as_str())
        .flatten();
    if failure_reference.is_none() && command_text.is_none() {
        return (retained_json, false, None);
    }

    let mut controls = serde_json::Map::new();
    if let Some(reference) = failure_reference {
        // This cancellation can be the only visible observation. Keep the
        // owner's exact continuation and output reference independently parseable.
        controls.insert("output_reference".into(), reference.clone());
        controls.insert("live_operations".into(), failure["live_operations"].clone());
    } else {
        for key in ["exit_code", "execution_state", "process_exited", "session_id",
                    "session_capabilities", "output_reference"] {
            if let Some(value) = result_value.get(key) {
                controls.insert(key.into(), value.clone());
            }
        }
        if failure.is_object() {
            let mut compact = serde_json::Map::new();
            for key in ["code", "execution_state", "dispatch_state", "effects", "retry_safe",
                        "live_operations"] {
                if let Some(value) = failure.get(key) {
                    compact.insert(key.into(), value.clone());
                }
            }
            controls.insert("tool_failure".into(), JsonValue::Object(compact));
        }
    }
    let controls = JsonValue::Object(controls);
    let (compact_controls, overflow, _) = bounded_serialized_json(&controls);
    let rendered = match (command_text, failure_reference) {
        (Some(text), None) => {
            let mut rendered = format!("exit_code: {}\n", result_value["exit_code"]);
            if let Some(error) = result_value["error"].as_str()
                .or_else(|| failure["message"].as_str())
            {
                rendered.push_str(error);
                rendered.push('\n');
            }
            rendered.push_str(text);
            if let Some(repair) = result_value["repair"].as_str() {
                rendered.push('\n');
                rendered.push_str(repair);
            } else if let Some(action) = failure["safe_next_actions"].as_array()
                .and_then(|actions| actions.last())
                .and_then(JsonValue::as_str)
            {
                rendered.push('\n');
                rendered.push_str(action);
            }
            rendered
        }
        _ => retained_json,
    };
    if overflow || compact_controls.len() == MAX_RETAINED_NESTED_RESULT_BYTES {
        // Do not cut a tool-issued handle in half. Route unusual large controls
        // through the settlement's own structured field and exact packet custody,
        // not the nominally bounded diagnostic preview.
        return (bounded_nested_preview(&rendered, MAX_RETAINED_NESTED_RESULT_BYTES), true, Some(controls));
    }
    let budget = MAX_RETAINED_NESTED_RESULT_BYTES.saturating_sub(compact_controls.len() + 1);
    let body = bounded_nested_preview(&rendered, budget);
    let truncated = body.len() < rendered.len();
    (format!("{compact_controls}\n{body}"), truncated, None)
}

fn bounded_nested_preview(text: &str, budget: usize) -> String {
    if text.len() <= budget {
        return text.to_owned();
    }
    if budget < ELISION.len() {
        return text[..floor_char_boundary(text, budget)].to_owned();
    }
    let (head_budget, tail_budget) = failure_excerpt_budget(budget);
    let head = floor_char_boundary(text, head_budget);
    let tail = ceil_char_boundary(text, text.len() - tail_budget);
    format!("{}{ELISION}{}", &text[..head], &text[tail..])
}

/// Exact identities let bounded fallback diagnostics recognize already printed commands.
#[expect(
    clippy::expect_used,
    reason = "serializing a string to an in-memory JSON string has no fallible keys or custom serializer; preserve exact escaped fingerprints"
)]
fn nested_output_fingerprints(
    tool: &ToolName,
    value: &JsonValue,
) -> Vec<(String, usize, [u8; 32])> {
    if tool.namespace.is_some()
        || !matches!(tool.name.as_str(), "exec_command" | "write_stdin")
        || value["repair"]
            .as_str()
            .is_some_and(|repair| !repair.is_empty())
    {
        return Vec::new();
    }
    let Some(output) = value["output"].as_str().filter(|output| output.len() >= 32) else {
        return Vec::new();
    };
    let escaped = serde_json::to_string(output).expect("string serialization");
    [output, &escaped[1..escaped.len() - 1]]
        .into_iter()
        .map(|text| {
            (
                text.chars().take(32).collect(),
                text.len(),
                Sha256::digest(text.as_bytes()).into(),
            )
        })
        .collect()
}

/// Identical display bodies cannot identify two independent failures. Keep
/// both receipts rather than guessing which native call caused the exception.
fn unique_reported_native_failure(results: &[CodeModeNestedResultEvidence], error: &str) -> Option<usize> {
    if let [first, second] = results
        && first.failed && second.failed && first.failure_identity.is_some()
        && first.failure_identity == second.failure_identity
    {
        return None;
    }
    let mut matches = results.iter().filter(|result|
        result.failed && result.failure_identity.is_some()
            && nested_failure_already_reported(result, error));
    let ordinal = matches.next()?.ordinal;
    matches.next().is_none().then_some(ordinal)
}

/// Match the complete display identity, not a lossy bounded excerpt. Reuse
/// the classifier's decoded envelope and stream comparison without allocating
/// another diagnostic string. Canonical receipts never serialize this sidecar.
fn nested_failure_already_reported(result: &CodeModeNestedResultEvidence, error: &str) -> bool {
    let Some(identity) = result.failure_identity.as_ref() else {
        return error.contains(result.output.as_str());
    };
    let Some(body) = error.strip_prefix("Error: ")
        .or_else(|| error.strip_prefix("Unhandled promise rejection: Error: "))
    else {
        return false;
    };
    struct MatchPrefix<'a>(&'a [u8]);
    impl std::io::Write for MatchPrefix<'_> {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if !self.0.starts_with(bytes) {
                return Err(std::io::ErrorKind::InvalidData.into());
            }
            self.0 = &self.0[bytes.len()..];
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut matcher = MatchPrefix(body.as_bytes());
    serde_json::to_writer(&mut matcher, identity).is_ok()
        && matcher.0.first().is_none_or(|byte| *byte == b'\n')
}

/// Whether the script already printed this retained result before the cell
/// ended. `text(result)` shows it JSON-escaped and `text(result.output)`
/// verbatim. Require the entire bounded payload, not matching ends: siblings
/// can share wrappers while carrying different diagnostics in the middle.
fn nested_result_already_emitted(result: &CodeModeNestedResultEvidence, emitted: &str) -> bool {
    if result
        .output_fingerprints
        .iter()
        .any(|(prefix, bytes, digest)| {
            // Repetition must not turn fallback deduplication into quadratic work.
            // Uncertain matches keep their diagnostic rather than dropping evidence.
            emitted.match_indices(prefix).take(32).any(|(start, _)| {
                emitted
                    .as_bytes()
                    .get(start..start.saturating_add(*bytes))
                    .is_some_and(|candidate| <[u8; 32]>::from(Sha256::digest(candidate)) == *digest)
            })
        })
    {
        return true;
    }
    // A short result costs little to repeat and is weak evidence of printing.
    const MIN_PAYLOAD_BYTES: usize = 32;
    let matches_output = |output: &str| {
        let payload = match output
            .strip_prefix("exit_code: ")
            .and_then(|rest| rest.split_once('\n'))
        {
            Some((_, output)) => output,
            None => output,
        };
        if payload.len() < MIN_PAYLOAD_BYTES {
            return false;
        }
        emitted.contains(payload)
            || serde_json::to_string(payload)
                .is_ok_and(|escaped| emitted.contains(&escaped[1..escaped.len() - 1]))
    };
    matches_output(&result.output)
        || serde_json::from_str(&result.output)
            .ok()
            .and_then(|raw| {
                codex_code_mode::model_visible_tool_result(
                    &ToolName::plain(&result.tool_name),
                    &raw,
                )
            })
            .is_some_and(|projected| matches_output(&projected.to_string()))
}

// Presentation only: never use this projection for a JavaScript tool return.
fn model_visible_nested_result(tool: &ToolName, value: JsonValue) -> JsonValue {
    if let Some(projected) = codex_code_mode::model_visible_tool_result(tool, &value) {
        return projected;
    }
    if tool.namespace.is_some() || !value.is_object() {
        return value;
    }
    if matches!(tool.name.as_str(), "exec_command" | "write_stdin") {
        // The shared projection returns None when no transport fields need
        // removal. That must not trigger a second, lossy lifecycle projection.
        return value;
    }
    value
}

fn nested_command_argv(tool_name: &ToolName, payload: &ToolPayload) -> Option<Vec<String>> {
    if tool_name.namespace.is_some()
        || !matches!(
            tool_name.name.as_str(),
            "exec_command" | "shell_command" | "unified_exec"
        )
    {
        return None;
    }
    let ToolPayload::Function { arguments } = payload else {
        return None;
    };
    let arguments = serde_json::from_str::<JsonValue>(arguments).ok()?;
    arguments
        .get("program")
        .and_then(JsonValue::as_str)
        .map(|program| {
            let mut command = vec![program.to_string()];
            command.extend(
                arguments
                    .get("args")
                    .and_then(JsonValue::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(JsonValue::as_str)
                    .map(str::to_string),
            );
            command
        })
        .or_else(|| {
            ["script_body", "cmd", "command"]
                .into_iter()
                .find_map(|field| match arguments.get(field) {
                    Some(JsonValue::String(command)) => Some(vec![command.clone()]),
                    Some(JsonValue::Array(command)) => command
                        .iter()
                        .map(|part| part.as_str().map(str::to_string))
                        .collect::<Option<Vec<_>>>(),
                    _ => None,
                })
        })
}

/// A patch envelope routed through a shell wrapper spawns a process, hides the
/// patch exit status behind the wrapper, and bypasses the native apply_patch
/// interception. When the typed tool is registered, fail fast with the exact
/// call form instead of running the wrapper.
fn wrapped_patch_rejection(
    tool_name: &ToolName,
    payload: &ToolPayload,
    apply_patch_available: bool,
) -> Option<String> {
    if !apply_patch_available {
        return None;
    }
    let command = nested_command_argv(tool_name, payload)?;
    if !command
        .iter()
        .any(|part| part.contains(APPLY_PATCH_ENVELOPE_MARKER))
        || is_native_apply_patch_invocation(&command)
        || !is_wrapped_apply_patch_invocation(&command)
    {
        return None;
    }
    Some(format!(
        "Patch envelopes must go through the apply_patch tool, not a shell wrapper: call `await tools.apply_patch(patch)` with the same `{APPLY_PATCH_ENVELOPE_MARKER}` body. The wrapped `{}` command was not run.",
        tool_name.name
    ))
}

fn is_wrapped_apply_patch_invocation(command: &[String]) -> bool {
    let script = match command {
        [script] => script.as_str(),
        _ => match codex_shell_command::parse_command::extract_shell_command(command) {
            Some((_, script)) => script,
            None => return false,
        },
    };
    // Recognize the complete PowerShell literal-pipeline shape. Marker-bearing
    // searches, printed examples, and ambiguous scripts use ordinary dispatch.
    let script = script.trim();
    for (opening, closing) in [("@'", "'@"), ("@\"", "\"@")] {
        if let Some(body) = script.strip_prefix(opening).and_then(|body| {
            body.strip_prefix("\r\n")
                .or_else(|| body.strip_prefix('\n'))
        }) && let Some((_, tail)) = body.split_once(&format!("\n{closing}"))
        {
            return matches!(
                tail.trim().strip_prefix('|').map(str::trim),
                Some("apply_patch" | "applypatch")
            );
        }
    }
    codex_shell_command::bash::try_parse_shell(script)
        .and_then(|tree| {
            codex_shell_command::bash::try_parse_word_only_commands_sequence(&tree, script)
        })
        .is_some_and(|commands| {
            commands.iter().any(|argv| {
                matches!(
                    argv.first().map(String::as_str),
                    Some("apply_patch" | "applypatch")
                )
            })
        })
}

/// Plain `apply_patch` heredoc forms are intercepted natively without a
/// process spawn; only wrapped or piped envelopes are rejected.
fn is_native_apply_patch_invocation(command: &[String]) -> bool {
    fn script_starts_with_apply_patch(script: &str) -> bool {
        let script = script.trim_start();
        script
            .strip_prefix("apply_patch")
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
    }
    fn program_stem(program: &str) -> String {
        if program.chars().any(char::is_whitespace) {
            return String::new();
        }
        std::path::Path::new(program)
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or(program)
            .to_ascii_lowercase()
    }
    match command {
        [script] => script_starts_with_apply_patch(script),
        [program, ..] if program_stem(program) == "apply_patch" => true,
        [shell, flag, script]
            if matches!(program_stem(shell).as_str(), "bash" | "sh" | "zsh")
                && matches!(flag.as_str(), "-lc" | "-c") =>
        {
            script_starts_with_apply_patch(script)
        }
        _ => false,
    }
}

// These checks apply only to native write_stdin, never to a script-provided
// status object, another tool's success, or a replay of stdin.
fn passive_delivery_args(tool: &ToolName, payload: &ToolPayload) -> Option<JsonValue> {
    if tool != &ToolName::plain("write_stdin") {
        return None;
    }
    let ToolPayload::Function { arguments } = payload else { return None };
    let args: JsonValue = serde_json::from_str(arguments).ok()?;
    (args["chars"].as_str().is_none_or(str::is_empty)
        && args["terminate"] != true
        && args["close_stdin"] != true
        && args["status_only"] != true
        && args["event_filter"].is_null()).then_some(args)
}

fn delivery_process_handle(args: &JsonValue) -> Option<(u32, uuid::Uuid)> {
    Some((u32::try_from(args["session_id"].as_u64()?).ok()?,
        uuid::Uuid::parse_str(args["incarnation"].as_str()?).ok()?))
}

fn cancelled_passive_delivery_wait(
    tool: &ToolName,
    payload: &ToolPayload,
    failure: &codex_protocol::tool_failure::ToolFailure,
) -> Option<DeliveryObservation> {
    use codex_protocol::tool_failure::{ToolEffectsState, ToolFailureCode};
    let args = passive_delivery_args(tool, payload)?;
    if failure.code != ToolFailureCode::Cancelled
        || failure.effects == ToolEffectsState::Reported
        || !args["wait_for_output"].as_bool().unwrap_or_else(|| args["yield_time_ms"].is_null())
    {
        return None;
    }
    let [operation] = failure.live_operations.as_slice() else { return None };
    if operation.tool != "write_stdin" || operation.arguments["chars"] != "" {
        return None;
    }
    let handle = delivery_process_handle(&args)?;
    (delivery_process_handle(&operation.arguments) == Some(handle))
        .then_some(DeliveryObservation::CancelledPassiveWait(handle))
}

fn collected_delivery_streams(
    tool: &ToolName,
    payload: &ToolPayload,
    result: &JsonValue,
) -> Option<DeliveryObservation> {
    let args = passive_delivery_args(tool, payload)?;
    // recover_streams asks for the closed owner's cumulative snapshot, not
    // just a later poll's delta. A status, cap-reduced, or still-draining
    // result cannot prove that the original observation debt is gone.
    if args["recover_streams"] != true
        || result["execution_state"] != "exited"
        || result["process_exited"] != true
        || !result["session_id"].is_null()
        || result["exit_code"] != 0
        || !result["error"].is_null()
        || result["output_reduced"] == true
        || result["streams_complete"] != true
        || !result["stdout"].is_string()
        || !result["stderr"].is_string()
    {
        return None;
    }
    Some(DeliveryObservation::CollectedTerminalStreams(delivery_process_handle(&args)?))
}

fn nested_command_state(
    tool_name: Option<&ToolName>,
    call_id: &str,
    payload: &ToolPayload,
    result: &JsonValue,
) -> Option<JsonValue> {
    let tool_name = tool_name?;
    // A native reuse receipt is settled historical evidence, not a process
    // lifecycle event. Keep the raw receipt and validation accounting, but
    // don't project it as an unstarted command failure or block delivery on it.
    if crate::validation_task::is_compilation_evidence_reuse(result) {
        return None;
    }
    let mut state = command_result_state(result)?;
    state["call_id"] = call_id.into();
    state["tool"] = tool_name.name.clone().into();
    if let ToolPayload::Function { arguments } = payload
        && let Ok(arguments) = serde_json::from_str::<JsonValue>(arguments)
    {
        if tool_name.name == "write_stdin" {
            state["polled_session_id"] = arguments["session_id"].clone();
        }
        // Display intent is not a claim that the script consumed the result.
        if arguments["max_output_tokens"] == 0
            && result["streams_complete"] == true
            && result["exit_code"] == 0
            && result["process_exited"] == true
            && result["session_id"].is_null()
            && result["error"].is_null()
        {
            state["display_suppressed"] = true.into();
        }
    }
    Some(state)
}

/// The owner confirmed the cancellation it was asked for, tree cleanup included. The nonzero
/// exit is then that cancellation's expected result, not a command failure to report.
fn cancellation_confirmed(state: &JsonValue) -> bool {
    state["execution_state"] == "exited"
        && state.pointer("/session_capabilities/shutdown")
            == Some(&JsonValue::from("shutdown_confirmed"))
}

/// Exact command controls shared by code-mode and history pressure receipts.
pub(crate) fn command_result_state(result: &JsonValue) -> Option<JsonValue> {
    // Command capability comes from the registered runtime, not a public-name
    // whitelist. Legacy shell forwarding returns the unified owner's contract.
    result.get("process_exited")?;
    let mut state = serde_json::json!({});
    for key in [
        "error",
        "environment_receipt",
        "chunk_id",
        "session_id",
        "exit_code",
        "execution_state",
        "session_capabilities",
        "process_exited",
        "search_no_match",
        "quiet_success",
        "success",
        "pending_deferred_completions",
        "output_complete",
        "output_reduced",
        "streams_complete",
        "recovery_scope",
        "raw_output_artifact_id",
        "raw_output_artifact_bytes",
        "raw_output_artifact_error",
        "raw_output_artifact_retention_limit_hit",
        "raw_output_artifact_retention_limit_reason",
    ] {
        if let Some(value) = result.get(key) {
            state[key] = value.clone();
        }
    }
    if let Some(repair) = result["repair"].as_str().filter(|repair| !repair.is_empty()) {
        state["repair"] = codex_utils_string::truncate_middle_chars(repair, 2_048).into();
    }
    // A ceiling-limited log is only a prefix: keep the owner's omitted-byte
    // statement with the limit flag wherever just this state survives.
    if result["raw_output_artifact_retention_limit_reason"] == "per_command_log_ceiling"
        && let Some(reason) = result
            .pointer("/output_reference/missing_bytes_reason")
            .filter(|reason| reason.is_string())
    {
        state["missing_bytes_reason"] = reason.clone();
    }
    if let Some(session_id) = result.get("session_id").filter(|id| id.as_u64().is_some())
        && let Some(incarnation) = result
            .pointer("/session_capabilities/incarnation")
            .and_then(JsonValue::as_str)
    {
        state["continuation"] = serde_json::json!({
            "tool": "write_stdin", "arguments": {"session_id": session_id, "incarnation": incarnation, "chars": ""}
        });
    }
    if let Some(recovery) = result.get("recovery").filter(|value| value.is_object()) {
        state["recovery"] = recovery.clone();
    } else if let Some(artifact_id) = result.get("raw_output_artifact_id")
        && let Some(selector) = result.get("recovery_selector")
    {
        state["recovery"] = serde_json::json!({
            "tool": "read_tool_output", "arguments": {
                "artifact_id": artifact_id,
                "selectors": [selector]
            }
        });
    }
    Some(state)
}

fn command_state_session(state: &JsonValue) -> Option<&JsonValue> {
    state
        .get("polled_session_id")
        .filter(|value| !value.is_null())
        .or_else(|| state.get("session_id").filter(|value| !value.is_null()))
}

/// Preserve the display identity of a large typed error without reading
/// settlement or recovery data back from its formatted message.
fn nested_failure_delivery_identity(error: &FunctionCallError, rendered_bytes: usize) -> Option<JsonValue> {
    if rendered_bytes <= MAX_RETAINED_NESTED_RESULT_BYTES
        || rendered_bytes > MAX_RETAINED_FAILURE_IDENTITY_BYTES
    {
        return None;
    }
    let mut object = serde_json::Map::new();
    object.insert("tool_failure".to_string(), serde_json::to_value(error.failure()).ok()?);
    codex_code_mode::omit_first_failure_history(&mut object);
    Some(JsonValue::Object(object))
}

fn build_nested_tool_payload(
    tool_kind: CodeModeToolKind,
    tool_name: &ToolName,
    input: Option<JsonValue>,
) -> Result<ToolPayload, String> {
    match tool_kind {
        CodeModeToolKind::Function
            if tool_name.namespace.is_none()
                && tool_name.name == codex_tools::TOOL_SEARCH_TOOL_NAME =>
        {
            build_tool_search_payload(tool_name, input)
        }
        CodeModeToolKind::Function => build_function_tool_payload(tool_name, input),
        CodeModeToolKind::Freeform => build_freeform_tool_payload(tool_name, input),
    }
}

fn build_tool_search_payload(
    tool_name: &ToolName,
    input: Option<JsonValue>,
) -> Result<ToolPayload, String> {
    let input = match input {
        None => serde_json::json!({}),
        Some(input @ JsonValue::Object(_)) => input,
        Some(_) => {
            return Err(format!(
                "tool `{tool_name}` expects a JSON object for arguments"
            ));
        }
    };
    let arguments = serde_json::from_value(input)
        .map_err(|err| format!("failed to parse tool `{tool_name}` arguments: {err}"))?;
    Ok(ToolPayload::ToolSearch { arguments })
}

fn build_function_tool_payload(
    tool_name: &ToolName,
    input: Option<JsonValue>,
) -> Result<ToolPayload, String> {
    let arguments = serialize_function_tool_arguments(tool_name, input)?;
    Ok(ToolPayload::Function { arguments })
}

fn serialize_function_tool_arguments(
    tool_name: &ToolName,
    input: Option<JsonValue>,
) -> Result<String, String> {
    match input {
        None => Ok("{}".to_string()),
        Some(JsonValue::Object(map)) => serde_json::to_string(&JsonValue::Object(map))
            .map_err(|err| format!("failed to serialize tool `{tool_name}` arguments: {err}")),
        Some(_) => Err(format!(
            "tool `{tool_name}` expects a JSON object for arguments"
        )),
    }
}

fn build_freeform_tool_payload(
    tool_name: &ToolName,
    input: Option<JsonValue>,
) -> Result<ToolPayload, String> {
    match input {
        Some(JsonValue::String(input)) => Ok(ToolPayload::Custom { input }),
        _ => Err(format!("tool `{tool_name}` expects a string input")),
    }
}



