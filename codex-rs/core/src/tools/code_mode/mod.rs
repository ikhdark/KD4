//! Code Mode service, nested dispatch, and packet admission.
//!
//! The source-bound KDR replays select packet reservation and the deferred
//! canonical write here. Observation, delivery, and rendering have separate
//! owners below.

mod command_control;
mod delegate;
mod delivery;
mod delivery_recovery;
mod dispatch_input;
mod execute_handler;
pub(crate) mod execute_spec;
mod nested_results;
mod operation_evidence;
mod packet_observation;
mod response_adapter;
mod response_projection;
mod runtime_response;
mod service;
mod wait_handler;
pub(crate) mod wait_spec;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use codex_code_mode::CellId;
use codex_code_mode::CodeModeNestedToolCall;
use codex_code_mode::CodeModeSession;
use codex_code_mode::CodeModeSessionProvider;
use codex_code_mode::NestedCancellation;
use codex_protocol::models::FunctionCallOutputContentItem;
use codex_tools::ToolName;
use codex_tools::ToolOutputOutcome;
use codex_tools::ToolOutputOutcomeContext;
use futures::FutureExt;
use serde::Serialize;
use serde_json::Value as JsonValue;
use tokio::sync::OnceCell;

use crate::FunctionCallError;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use crate::session::turn_execution::CodeModeToolResult;
use crate::tools::context::RequiredToolTerminalCause;
use crate::tools::parallel::ToolCallRuntime;
use crate::tools::parallel::required_tool_error_terminal_cause;
use crate::tools::parallel::required_tool_terminal_cause;
use crate::tools::router::ToolCall;
use crate::tools::router::ToolCallSource;

use command_control::command_state_session;
use command_control::nested_command_state;
use command_control::script_visible_nested_result;
use delegate::CodeModeDispatchBroker;
use delivery::CodeModeDeliveryIntent;
use delivery::DeliveryObservation;
use delivery::RetainedDeliveryAnswer;
use delivery::cancelled_passive_delivery_wait;
use delivery::collected_delivery_streams;
use delivery_recovery::DeliveryArtifactCoverage;
use dispatch_input::build_nested_tool_payload;
use dispatch_input::wrapped_patch_rejection;
use nested_results::bounded_failed_nested_json;
use nested_results::bounded_failed_nested_text;
use nested_results::bounded_serialized_json;
use nested_results::nested_failure_delivery_identity;
use nested_results::nested_output_fingerprints;
use nested_results::retain_failed_dispatch_result;
use nested_results::retained_nested_output;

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

const MAX_RETAINED_NESTED_RESULTS: usize = 2;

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
// Each unfinished nested call is charged for both an originating artifact
// and a selector-scoped projection until the owner knows its outcome.
const MAX_TURN_DELIVERY_OBLIGATIONS: usize = 1024;

impl CodeModeService {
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

    fn packet_admission_refusal(
        kind: &'static str,
        message: &'static str,
        budget: Option<(usize, usize, usize)>,
    ) -> codex_protocol::tool_failure::ToolFailure {
        use codex_protocol::tool_failure::{ToolDispatchState, ToolFailure, ToolFailureCode};
        let mut failure = ToolFailure::no_effects(ToolFailureCode::Failed, message);
        failure.dispatch_state = Some(ToolDispatchState::NotAdmitted);
        failure.safe_next_actions = vec![message.to_string()];
        failure.details = Some(match budget {
            Some((used, requested, limit)) => serde_json::json!({
                "kind": kind, "used": used, "requested": requested, "limit": limit,
            }),
            None => serde_json::json!({ "kind": kind }),
        });
        failure
    }

    fn admit_packet_call(
        &self,
        cell_id: &CellId,
        identity_bytes: usize,
        recovery_arguments: Option<&JsonValue>,
    ) -> Result<(usize, bool), codex_protocol::tool_failure::ToolFailure> {
        let cell_closed = || Self::packet_admission_refusal(
            "cell_closed",
            "Code Mode cell is closed; recover earlier operations through their owners. Do not replay the cell.",
            None,
        );
        let mut admission = self
            .packet_admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let packet = admission.cells.get(cell_id.as_str()).ok_or_else(cell_closed)?;
        let mut recovery_only = false;
        if let Some(turn_id) = packet.turn_id.as_deref() {
            let same_turn = || admission.cells.values()
                .chain(admission.terminal_cells.values())
                .filter(|metrics| metrics.turn_id.as_deref() == Some(turn_id));
            let closed = admission.closed_recovery.get(turn_id);
            let charges = same_turn().map(|metrics| {
                metrics.delivery_recovery.len()
                    .saturating_add(metrics.pending_recovery_metadata.len().saturating_mul(2))
            }).sum::<usize>() + closed.into_iter().flatten().map(|cell| cell.len()).sum::<usize>();
            if charges.saturating_add(2) > MAX_TURN_DELIVERY_OBLIGATIONS {
                recovery_only = recovery_arguments.is_some_and(|arguments| {
                    let Some(id) = arguments["artifact_id"].as_str() else { return false };
                    let Some(selectors) = arguments["selectors"].as_array() else { return false };
                    let coverage = same_turn().filter_map(|metrics| metrics.delivery_recovery.get(id))
                        .chain(closed.into_iter().flatten().filter_map(|cell| cell.get(id)));
                    coverage.into_iter().any(|coverage| coverage.contains_byte_recovery(selectors))
                });
                if !recovery_only {
                    return Err(Self::packet_admission_refusal(
                        "turn_recovery_capacity",
                        "Code Mode turn recovery capacity reached; use read_tool_output with the exact pending byte-recovery selectors before starting new work.",
                        Some((charges, 2, MAX_TURN_DELIVERY_OBLIGATIONS)),
                    ));
                }
            }
        }
        let metrics = admission.cells.get_mut(cell_id.as_str()).ok_or_else(cell_closed)?;
        // Each in-flight callback can produce at most one owner-drained
        // continuation, including arrivals that finish before the next yield.
        // Reserve headroom before dispatch; a recorded receipt is never dropped.
        let pending = metrics.pending_recovery_metadata.len().saturating_add(
            self.dispatch_broker.pending_continuation_count(cell_id),
        );
        if pending >= delegate::MAX_PENDING_CONTINUATIONS_PER_CELL {
            return Err(Self::packet_admission_refusal(
                "cell_continuation_capacity",
                "Code Mode continuation capacity reached; await started work and use yield_control() to deliver receipts before continuing unexecuted work.",
                Some((pending, 1, delegate::MAX_PENDING_CONTINUATIONS_PER_CELL)),
            ));
        }
        // Worst-case JSON escaping of identities plus the bounded preview or
        // artifact descriptor. Reservations include failed calls and pending
        // retention; repeated small results cannot grow an uncharged index.
        let bytes = identity_bytes
            .saturating_mul(6)
            .saturating_add(PACKET_RECOVERY_METADATA_BASE_BYTES);
        let total = metrics.recovery_metadata_bytes.saturating_add(bytes);
        if total > MAX_PACKET_RECOVERY_METADATA_BYTES {
            metrics.delivery_blocked = true;
            return Err(Self::packet_admission_refusal(
                "packet_recovery_metadata_capacity",
                "Code Mode recovery metadata capacity reached; await started work and use yield_control() to deliver retained receipts before continuing only unexecuted work; do not replay the cell.",
                Some((metrics.recovery_metadata_bytes, bytes, MAX_PACKET_RECOVERY_METADATA_BYTES)),
            ));
        }
        let ordinal = metrics.next_nested_ordinal;
        metrics.next_nested_ordinal = metrics.next_nested_ordinal.saturating_add(1);
        metrics.recovery_metadata_bytes = total;
        metrics.pending_recovery_metadata.insert(ordinal, bytes);
        Ok((ordinal, recovery_only))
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
                // The native partial read still owes exact byte coverage, registered
                // in record_delivery_evidence. It is not a successful tool result,
                // but it need not permanently poison this cell's final delivery.
                Some(DeliveryObservation::ScopedArtifactRecovery) => {}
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
}

fn required_nested_tool_terminal_cause(
    outcome_context: ToolOutputOutcomeContext,
    signal: Option<&JsonValue>,
) -> Option<RequiredToolTerminalCause> {
    required_tool_terminal_cause(outcome_context, signal)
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
    use codex_protocol::protocol::HookEventName;
    let no_dispatch_hooks = !exec.session.hooks().has_handler_for(HookEventName::PreToolUse)
        && !exec.session.hooks().has_handler_for(HookEventName::PostToolUse);
    let native_read_without_hooks =
        no_dispatch_hooks && tool_runtime.is_native_file_read(&tool_name);
    let recovery_arguments = (native_read_without_hooks
        && tool_name == ToolName::plain("read_tool_output"))
        .then(|| input.as_ref()).flatten();
    let (packet_ordinal, recovery_only) = exec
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
            recovery_arguments,
        )
        .map_err(|mut failure| {
            if let Some(JsonValue::Object(details)) = failure.details.as_mut() {
                details.insert("call_id".to_string(), serde_json::json!(&nested_call_id));
                details.insert("cell_id".to_string(), serde_json::json!(cell_id.as_str()));
                details.insert("runtime_tool_call_id".to_string(), serde_json::json!(&runtime_tool_call_id));
            }
            FunctionCallError::structured(failure)
        })?;
    let dispatch_state = Arc::new(crate::tools::context::ToolDispatchState::new());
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
                &tool_name, Arc::new(serde_json::json!({"tool_failure":failure.failure(),
                    "payload_authority":"requested"})), &error);
            if let Some(previous) = operation_evidence::publish_rejection(
                &exec, &cell_id, &nested_call_id, parent_tool_call_id.as_deref(), &runtime_tool_call_id,
                &tool_name, tool_kind, None, &error, request_started_at.elapsed(), retention.map(|retention| retention.work),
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
        &exec.turn.cwd_uri(),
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
            let failure_result = Arc::new(failure_result);
            let (retention, exact, transport_receipt) = retain_failed_dispatch_result(
                &exec, &cell_id, packet_ordinal, &nested_call_id,
                &tool_name, Arc::clone(&failure_result), &message,
            ).map_or((None, None, None), |retention| {
                (Some(retention.work), retention.exact, retention.transport_receipt)
            });
            let previous = operation_evidence::publish(
                &exec,
                &cell_id,
                &nested_call_id,
                parent_tool_call_id.as_deref(),
                &runtime_tool_call_id,
                &tool_name,
                &payload,
                failure_result,
                true,
                dispatch_started_at.elapsed(),
                exact,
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
            if let Some(receipt) = transport_receipt {
                let mut failure = owner_failure;
                failure.details = Some(receipt);
                return Err(FunctionCallError::structured(failure));
            }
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
    let scoped_artifact_recovery = native_read_without_effects
        && outcome_context.outcome == ToolOutputOutcome::Failure
        && !recovery_only
        && !failure_is_error
        && !cancellation.token().is_cancelled()
        && tool_name == ToolName::plain("read_tool_output")
        && delivery_recovery::recoverable_command_log_byte_omissions(&result_value).is_some();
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
            recovery_only,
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
    let oversized = result_bytes > nested_results::MAX_INLINE_RUNTIME_RESULT_BYTES;
    // Oversized failures need the original structured envelope, not a
    // producer artifact that may contain only stdout or a different view.
    let mut recovery_artifact = retained_artifact.filter(|_| !(nested_failed && oversized));
    let inline_recovery = recovery_artifact.is_none() && !needs_source_pin
        && exec.session.services.code_mode_service.try_record_inline_packet_recovery(
            &cell_id, packet_ordinal, result_bytes, || serde_json::json!({
                "call_id":nested_call_id, "tool_name":tool_name.to_string(),
                "native_artifact_read":native_read_without_hooks,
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
        (defer_retention && result_bytes >= operation_evidence::MAX_INLINE_RECEIPT_BYTES)
            .then(|| Arc::new(std::sync::OnceLock::new()));
    let retention_owner = retention_id.map(|id| {
        crate::tools::command_output_artifact::reserve_canonical_retention(
            &exec.turn.config.codex_home, &exec.session.thread_id.to_string(), id,
        )
    });
    // Reserve a transport-safe representation before the remote bridge tries
    // encoding. Raw result bytes remain canonical; transport never reruns the
    // producer or converts its completed success into a frame-size failure.
    let large_result_receipt = oversized.then(|| {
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
    let result_value = Arc::new(result_value);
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
                let canonical = codex_tools::CanonicalToolResult::json_bytes(&result_value);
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
        Arc::clone(&result_value),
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
            result_value.as_ref().clone(),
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
        delivery_observation: if scoped_artifact_recovery && !cancellation.token().is_cancelled() {
            Some(DeliveryObservation::ScopedArtifactRecovery)
        } else {
            (no_dispatch_hooks && !nested_failed && !cancellation.token().is_cancelled())
                .then(|| collected_delivery_streams(&tool_name, &payload, &script_result))
                .flatten()
        },
        ordinal: packet_ordinal,
        call_id: nested_call_id.clone(),
        parent_call_id: parent_tool_call_id,
        parent_cell_id: cell_id.to_string(),
        runtime_tool_call_id,
        tool_name: tool_name.to_string(),
        output: retained_output,
        output_truncated: output_truncated || preview_truncated,
    };
    let scoped_artifact_recovery = nested_result.delivery_observation
        == Some(DeliveryObservation::ScopedArtifactRecovery);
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
            scoped_artifact_recovery,
        },
        &receipts,
    );

    if failure_is_error
        && matches!(
            outcome_context.outcome,
            ToolOutputOutcome::Failure | ToolOutputOutcome::TimedOut
        )
    {
        let failure = result_value.get("tool_failure").and_then(|value| {
            use serde::Deserialize;
            if oversized {
                // Avoid decoding and allocating the original bulky details
                // only to discard them. Preserve the owner's control fields.
                let controls = value.as_object()?.iter()
                    .filter(|(key, _)| key.as_str() != "details")
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect();
                codex_protocol::tool_failure::ToolFailure::deserialize(JsonValue::Object(controls)).ok()
            } else {
                codex_protocol::tool_failure::ToolFailure::deserialize(value).ok()
            }
        });
        let failure = match failure {
            Some(mut failure) => {
                if oversized {
                    failure.details = Some(script_result);
                }
                failure
            }
            None => {
                let mut failure = codex_protocol::tool_failure::ToolFailure::new(
                    codex_protocol::tool_failure::ToolFailureCode::Failed,
                    format!("tool `{tool_name}` returned a failed result"),
                );
                failure.execution_state = codex_protocol::tool_failure::ToolExecutionState::Completed;
                failure.details = Some(script_result);
                failure
            }
        };
        return Err(FunctionCallError::structured(failure));
    }
    // Promise fulfillment means the result was delivered, not that the tool
    // succeeded. For failures deliberately returned as data, expose the
    // owner's verdict to JS (including run_graph) without changing the
    // canonical payload, its retention, or the model projection.
    let mut script_result = script_result;
    if !failure_is_error
        && matches!(
            outcome_context.outcome,
            ToolOutputOutcome::Failure | ToolOutputOutcome::TimedOut
        )
        && let Some(fields) = script_result.as_object_mut()
    {
        fields.insert("success".into(), JsonValue::Bool(false));
    }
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
