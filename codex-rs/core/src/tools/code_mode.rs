//! Code Mode entry points and shared service, packet and receipt state.
//! Dispatch, admission, observation and presentation have separate owners.

mod bounded_json;
mod command_control;
pub(crate) use command_control::RUNNING_COMMAND_SESSION_ID;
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

mod runtime_response;
mod search_slices;
mod service;
mod wait_handler;
pub(crate) mod wait_spec;
mod output_budget;
mod packet;
mod receipt_status;
mod cell_lease;
mod packet_retention;
mod cell_termination;
mod decision_wait;
mod wait_evidence;

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;

use codex_code_mode::CodeModeSession;
use codex_code_mode::CodeModeSessionProvider;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_tools::ToolName;
use tokio::sync::OnceCell;

use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;

use bounded_json::BoundedJsonWriter;
use delegate::CodeModeDispatchBroker;
use nested_dispatch::call_nested_tool;

pub(crate) use command_state::command_owns_work;
pub(crate) use command_state::command_result_state;
pub(crate) use command_state::state_process_handle;

pub(crate) use runtime_response::is_code_mode_cell_item;
pub(crate) use response_projection::SCRIPT_COMPLETED;
pub(crate) use execute_handler::CodeModeExecuteHandler;
pub(crate) use wait_handler::CodeModeWaitHandler;
pub(crate) use wait_handler::NESTED_DEFAULT_POLL;
pub(crate) use output_budget::CELL_RECOVERY_NOTICE_RESERVE_TOKENS;
pub(crate) use output_budget::packet_output_limit;
use packet::CodeModeNestedResultEvidence;
use packet::CodeModeNestedTerminal;
use packet::CodeModePacketAdmission;
use packet::CodeModePacketMetrics;
use packet::CodeModePacketReceipt;
use packet::PacketRetentionTail;
use packet::PendingNestedCall;
use receipt_status::no_effects;
use receipt_status::receipt_status;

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
