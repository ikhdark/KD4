//! Admit and settle nested work, reserving recovery space before dispatch.
//! Retention stays ordered even when the packet observer leaves.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use codex_code_mode::CellId;
use codex_protocol::models::FunctionCallOutputContentItem;
use futures::FutureExt;
use serde_json::Value as JsonValue;

use crate::session::session::Session;
use crate::tools::context::RequiredToolTerminalCause;

use super::BoundedJsonWriter;
use super::CodeModeNestedResultEvidence;
use super::CodeModeNestedTerminal;
use super::CodeModePacketMetrics;
use super::CodeModeService;
use super::PacketRetentionTail;
use super::PendingNestedCall;
use super::command_control::command_state_session;
use super::delegate;
use super::delivery::DeliveryObservation;
use super::operation_evidence;

struct PacketArchiveReservation {
    pending: Arc<std::sync::atomic::AtomicUsize>,
    _cell_permit: Option<Arc<tokio::sync::OwnedSemaphorePermit>>,
}

impl Drop for PacketArchiveReservation {
    fn drop(&mut self) {
        self.pending.fetch_sub(1, Ordering::Relaxed);
    }
}

const MAX_RETAINED_NESTED_RESULTS: usize = 2;

// Bounded receipts for nested work the script stopped waiting for.
const MAX_UNOBSERVED_SETTLEMENTS: usize = 8;
pub(super) const MAX_LISTED_UNSETTLED_NESTED_CALLS: usize = 16;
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
    pub(super) fn record_packet_call_identity(
        &self,
        identity: operation_evidence::CallIdentity<'_>,
        ordinal: usize,
        dispatch: Arc<crate::tools::context::ToolDispatchState>,
        native_read_without_hooks: bool,
    ) {
        let operation_evidence::CallIdentity {
            cell_id, call_id, parent_call_id, runtime_tool_call_id, tool_name, ..
        } = identity;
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
                        "call_id": call_id, "tool_name": tool_name.to_string(),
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
    pub(super) fn record_unobserved_settlement(&self, cell_id: &CellId, settlement: JsonValue) {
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

    pub(super) fn admit_packet_call(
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
            }).sum::<usize>() + closed.into_iter().flatten().map(std::collections::HashMap::len).sum::<usize>();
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

    pub(super) fn try_record_inline_packet_recovery(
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

    pub(super) fn queue_packet_retention(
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

    pub(super) fn record_packet_recovery(&self, cell_id: &CellId, ordinal: usize, recovery: JsonValue) -> bool {
        let mut admission = self.packet_admission.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(metrics) = admission.metrics_mut(cell_id.as_str()) {
            metrics.nested_recovery.insert(ordinal, recovery);
            return true;
        }
        false
    }

    pub(super) fn complete_packet_call(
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
        if let Some(mut nested_result) = nested_result {
            // Unlike a hook failure, advisory evidence must not turn a
            // successful, potentially already corrected edit into a failed cell.
            if let Some(text) = nested_result.patch_advisory.take() {
                metrics.post_tool_use_feedback.push(FunctionCallOutputContentItem::InputText { text });
            }
            metrics.nested_recovery.entry(ordinal).or_insert_with(|| {
                serde_json::json!({
                    "call_id": nested_result.call_id, "tool_name": nested_result.tool_name,
                    "failed": nested_result.failed, "output": nested_result.output,
                    "output_truncated": nested_result.output_truncated,
                    "recovery_available": !nested_result.output_truncated,
                })
            });
            if let Some(state) = &nested_result.command_state {
                let mut next = state.clone();
                if let Some(session) = command_state_session(state) {
                    let incarnation = |value: &JsonValue| {
                        value.pointer("/session_capabilities/incarnation")
                            .or_else(|| value.get("incarnation")).and_then(JsonValue::as_str)
                            .and_then(|id| uuid::Uuid::parse_str(id).ok())
                    };
                    if let Some(index) = metrics.command_states.iter().position(|previous| {
                        command_state_session(previous) == Some(session)
                            && incarnation(previous) == incarnation(state)
                    }) {
                        let mut previous = metrics.command_states.remove(index);
                        super::command_control::retain_observations(&mut previous, &mut next);
                    }
                }
                metrics.command_states.push(next);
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
