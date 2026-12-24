//! Code Mode entry points and shared service, packet and receipt state.
//! Dispatch, admission, observation and presentation have separate owners.

mod bounded_json;
mod command_control;
mod command_state;
mod delegate;
mod delivery;
mod delivery_recovery;
mod dispatch_input;
mod execute_handler;
pub(crate) mod execute_spec;
pub(super) mod failure_ui;
mod nested_dispatch;
mod nested_results;
mod operation_evidence;
mod packet_admission;
mod packet_observation;
mod patch_review;
mod response_adapter;
mod response_projection;

pub(crate) const CELL_RECOVERY_NOTICE_RESERVE_TOKENS: usize = 192;
mod runtime_response;
mod search_slices;
mod service;
mod wait_handler;
pub(crate) mod wait_spec;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;

use codex_code_mode::CodeModeSession;
use codex_code_mode::CodeModeSessionProvider;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_tools::ToolName;
use serde::Serialize;
use serde_json::Value as JsonValue;
use tokio::sync::OnceCell;

use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use crate::tools::context::RequiredToolTerminalCause;

use bounded_json::BoundedJsonWriter;
use delegate::CodeModeDispatchBroker;
use delivery::CodeModeDeliveryIntent;
use delivery::DeliveryObservation;
use delivery::RetainedDeliveryAnswer;
use delivery_recovery::DeliveryArtifactCoverage;
use nested_dispatch::call_nested_tool;
use packet_admission::MAX_LISTED_UNSETTLED_NESTED_CALLS;

pub(crate) use command_state::command_owns_work;
pub(crate) use command_state::command_result_state;

pub(crate) use execute_handler::CodeModeExecuteHandler;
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

/// Essential-inline marker: the model-visible packet omits output that the
/// canonical artifact retains, so admission must name that artifact.
pub(crate) const VISIBLE_OUTPUT_TRUNCATED_KEY: &str = "visible_output_truncated";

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

/// Internal owner proof; never accepted from script output or model input.
pub(crate) const INTERRUPTION_CHECKPOINT_SIGNAL: &str = "code_mode_interruption_checkpoint";

#[derive(Clone)]
pub(crate) struct ExecContext {
    pub(super) session: Arc<Session>,
    pub(super) turn: Arc<TurnContext>,
}

pub(crate) fn packet_output_limit(turn: &TurnContext) -> usize {
    let ceiling = codex_code_mode::MAX_OUTPUT_TOKENS_PER_EXEC_CALL;
    turn.config.tool_output_token_limit.unwrap_or(ceiling).min(ceiling)
}

impl ExecContext {
    fn packet_output_limit(&self) -> usize {
        packet_output_limit(&self.turn)
    }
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
    shutting_down: AtomicBool,
}

impl CodeModeService {
    fn lock_packets(&self) -> std::sync::MutexGuard<'_, CodeModePacketAdmission> {
        self.packet_admission.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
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
        self.cells.get_mut(cell_id).or_else(|| self.terminal_cells.get_mut(cell_id))
    }

    fn turn_cells<'a>(&'a self, turn_id: &'a str) -> impl Iterator<Item = &'a CodeModePacketMetrics> {
        self.cells.values().chain(self.terminal_cells.values())
            .filter(move |cell| cell.turn_id.as_deref() == Some(turn_id))
    }

    fn turn_cells_mut<'a>(&'a mut self, turn_id: &'a str) -> impl Iterator<Item = &'a mut CodeModePacketMetrics> {
        self.cells.values_mut().chain(self.terminal_cells.values_mut())
            .filter(move |cell| cell.turn_id.as_deref() == Some(turn_id))
    }
}

type PacketRetentionTail = futures::future::Shared<futures::future::BoxFuture<'static, ()>>;

#[derive(Default)]
struct CodeModePacketMetrics {
    receipt_permit: Option<Arc<tokio::sync::OwnedSemaphorePermit>>,
    archive_tail: Option<PacketRetentionTail>,
    archive_pending: Option<Arc<std::sync::atomic::AtomicUsize>>,
    // Stays with the receipt across yields, sealing and later observation.
    parent_call_id: Option<String>,
    edit_draft: Option<String>,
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
    process_handles: std::collections::BTreeSet<(u32, uuid::Uuid)>,
    next_nested_ordinal: usize,
    // Cumulative owner proof, independent of bounded packet presentation.
    settled_no_effect_calls: usize,
    // Pre-admission steering is neither a started call nor a failed tool.
    input_change_refusals: usize,
    post_tool_use_feedback: Vec<FunctionCallOutputContentItem>,
    nested_results: Vec<CodeModeNestedResultEvidence>,
    nested_recovery: std::collections::BTreeMap<usize, JsonValue>,
    inline_recovery_bytes: usize,
    recovery_metadata_bytes: usize,
    /// Charge and name each admitted call until the callback settles.
    pending_calls: std::collections::BTreeMap<usize, PendingNestedCall>,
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

// Decode only actual wire strings. Missing, malformed and future statuses
// never establish an affirmative owner fact.
fn receipt_status<'a, T: serde::Deserialize<'a>>(value: &'a JsonValue) -> Option<T> {
    value.as_str()?;
    T::deserialize(value).ok()
}

fn no_effects(receipt: &JsonValue) -> bool {
    receipt_status(&receipt["effects"]) == Some(codex_protocol::tool_failure::ToolEffectsState::None)
}

struct PendingNestedCall {
    continuation_reserved: bool,
    metadata_bytes: usize,
    inline_bytes: usize,
    identity: JsonValue,
    dispatch: Arc<crate::tools::context::ToolDispatchState>,
    last_observation: Option<JsonValue>,
    native_read_without_hooks: bool,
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
    patch_advisory: Option<String>,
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

struct CodeModePacketReceipt {
    owner_observed: bool,
    edit_draft: Option<String>,
    command_states: Vec<JsonValue>,
    process_handles: std::collections::BTreeSet<(u32, uuid::Uuid)>,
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
