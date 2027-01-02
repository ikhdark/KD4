//! Admit and settle nested work, reserving recovery space before dispatch.
//! Retention stays ordered even when the packet observer leaves.

use std::sync::Arc;

use codex_code_mode::CellId;
use codex_protocol::models::FunctionCallOutputContentItem;
use serde_json::Value as JsonValue;

use crate::tools::parallel::required_terminal::RequiredToolTerminalCause;

use super::BoundedJsonWriter;
use super::CodeModeNestedResultEvidence;
use super::CodeModeNestedTerminal;
use super::CodeModePacketMetrics;
use super::CodeModeService;
use super::PendingNestedCall;
use crate::tools::code_mode::command_state::command_state_session;
use super::delegate;
use super::delivery::DeliveryObservation;
use super::delivery_recovery::next_delivery_recovery;
use super::delivery_recovery::recovery_source_owner;
use super::nested_results::CanonicalRetention;
use super::operation_evidence;

const CELL_CLOSED: &str =
    "Code Mode cell is closed; recover earlier operations through their owners. Do not replay the cell.";
const TURN_RECOVERY_CAPACITY: &str = "Code Mode turn recovery capacity reached.";
const RECOVER_TURN_EVIDENCE: &str =
    "Call await select_output(details.recovery) and use what it returns, then send this call again.";
const SETTLE_TURN_INFLIGHT: &str =
    "No artifact recovery is pending. Let already admitted calls settle before continuing unexecuted work.";
const CONTINUATION_CAPACITY: &str =
    "This cell holds as many read receipts as it can. Do only the unexecuted work in a new cell.";
const RECOVERY_METADATA_CAPACITY: &str =
    "This cell holds as many result records as it can. Do only the unexecuted work in a new cell.";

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
const LARGEST_USUAL_CALL_RECORD_BYTES: usize = 2 * PACKET_RECOVERY_METADATA_BASE_BYTES;
// Each unfinished nested call is charged for both an originating artifact
// and a selector-scoped projection until the owner knows its outcome.
const MAX_TURN_DELIVERY_OBLIGATIONS: usize = 1024;

pub(super) enum InlineResult<'a> {
    Script { value: &'a mut JsonValue, bytes: usize },
    Canonical { bytes: usize },
}

impl InlineResult<'_> {
    fn bytes(&self) -> usize {
        match self {
            Self::Script { bytes, .. } | Self::Canonical { bytes } => *bytes,
        }
    }

    fn prepare(self, mut recovery: JsonValue) -> Option<(JsonValue, usize)> {
        let mut counter = BoundedJsonWriter::new(0);
        if let Self::Script { value, bytes } = self {
            // Count only the envelope. The script packet measured this exact
            // value after wrapping; canonical artifact sizes are not that proof.
            let slot = recovery.pointer_mut("/outcome/result")?;
            if !slot.is_null() {
                return None;
            }
            if bytes != 0 {
                serde_json::to_writer(&mut counter, &recovery).ok()?;
                let total = counter.total_bytes.checked_sub(b"null".len())?.checked_add(bytes)?;
                // Copy through serde with the two enclosing containers present
                // so the JSON depth limit still applies to the complete packet.
                recovery["outcome"]["result"] = value.take();
                let packet = serde_json::to_value(&recovery);
                *value = recovery["outcome"]["result"].take();
                return Some((packet.ok()?, total));
            }
            // Zero is the script serializer's failure sentinel, not a size.
            *slot = value.clone();
        }
        serde_json::to_writer(&mut counter, &recovery).ok()?;
        Some((recovery, counter.total_bytes))
    }
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum AdmissionRefusal {
    CellClosed,
    TurnRecoveryCapacity,
    CellContinuationCapacity,
    PacketRecoveryMetadataCapacity,
}

impl CodeModePacketMetrics {
    /// Replace the worst case reserved for a call by what its entry takes, so
    /// that a wide batch of small reads does not run out of reserved space.
    fn charge_settled_metadata(&mut self, ordinal: usize, reserved: usize) {
        let entry = self.nested_recovery.get(&ordinal);
        // The final reference can be larger than the pending one.
        if entry.is_some_and(|entry| {
            entry["outcome"]["canonical_retention"] == serde_json::json!(CanonicalRetention::Pending)
        }) {
            self.unsettled_reservations.insert(ordinal, reserved);
            return;
        }
        let mut counter = BoundedJsonWriter::new(0);
        if entry.is_some_and(|entry| serde_json::to_writer(&mut counter, entry).is_err()) {
            return;
        }
        // Identities also appear in settlement receipts and keep their charge.
        let used = reserved
            .saturating_sub(PACKET_RECOVERY_METADATA_BASE_BYTES)
            .saturating_add(counter.total_bytes)
            .min(reserved);
        self.recovery_metadata_bytes = self.recovery_metadata_bytes.saturating_sub(reserved - used);
    }
}

impl CodeModeService {
    fn packet_admission_refusal(
        kind: AdmissionRefusal,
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

    /// The calls that still run, and the receipts that wait for the next packet.
    fn running_and_retained(&self, cell_id: &CellId, metrics: &CodeModePacketMetrics) -> (usize, usize) {
        let running = metrics.pending_calls.values().filter(|call| call.continuation_reserved).count();
        (running, self.dispatch_broker.pending_continuation_count(cell_id))
    }

    /// Only wait when settling already dispatched work can release room.
    /// Held receipts leave with the cell's next packet; let normal admission refuse.
    pub(super) fn launch_backpressured(&self, cell_id: &CellId) -> bool {
        let admission = self.lock_packets();
        let Some(metrics) = admission.cells.get(cell_id.as_str()) else { return false };
        let (running, retained) = self.running_and_retained(cell_id, metrics);
        let receipts = retained < delegate::MAX_PENDING_CONTINUATIONS_PER_CELL
            && (running >= delegate::MAX_RUNNING_CALLS_PER_CELL
                || running.saturating_add(retained) >= delegate::MAX_PENDING_CONTINUATIONS_PER_CELL);
        // A running call is charged its worst case, which settling reduces to what it takes.
        let metadata = metrics.recovery_metadata_bytes.saturating_add(LARGEST_USUAL_CALL_RECORD_BYTES)
            > MAX_PACKET_RECOVERY_METADATA_BYTES;
        receipts || (metadata && !metrics.pending_calls.is_empty())
    }

    pub(super) fn admit_packet_call(
        &self,
        identity: operation_evidence::CallIdentity<'_>,
        dispatch: Arc<crate::tools::context::ToolDispatchState>,
        recovery_arguments: Option<&JsonValue>,
    ) -> Result<(usize, bool), codex_protocol::tool_failure::ToolFailure> {
        let operation_evidence::CallIdentity {
            exec, cell_id, call_id, parent_call_id, runtime_tool_call_id, tool_name, ..
        } = identity;
        let name = tool_name.to_string();
        let identity_bytes = call_id.len()
            .saturating_add(name.len())
            .saturating_add(parent_call_id.map_or(0, str::len))
            .saturating_add(cell_id.as_str().len())
            .saturating_add(runtime_tool_call_id.len());
        let cell_closed = || Self::packet_admission_refusal(
            AdmissionRefusal::CellClosed,
            CELL_CLOSED,
            None,
        );
        let mut admission = self.lock_packets();
        let packet = admission.cells.get(cell_id.as_str()).ok_or_else(cell_closed)?;
        let mut recovery_only = false;
        if let Some(turn_id) = packet.turn_id.as_deref() {
            let recovery_maps = || admission.turn_recovery_maps(turn_id);
            let charges = recovery_maps().map(std::collections::HashMap::len).sum::<usize>()
                + admission.turn_cells(turn_id)
                    .map(|metrics| metrics.pending_calls.len().saturating_mul(2)).sum::<usize>();
            if charges.saturating_add(2) > MAX_TURN_DELIVERY_OBLIGATIONS {
                recovery_only = recovery_arguments.is_some_and(|arguments| {
                    let Some(id) = arguments["artifact_id"].as_str() else { return false };
                    let Some(selectors) = arguments["selectors"].as_array() else { return false };
                    let coverage = recovery_maps().filter_map(|map| map.get(id));
                    let Some(owner) = recovery_source_owner(arguments, exec.session.thread_id) else {
                        return false;
                    };
                    coverage.into_iter().any(|coverage| coverage.contains_recovery(selectors, owner))
                });
                if !recovery_only {
                    let mut failure = Self::packet_admission_refusal(
                        AdmissionRefusal::TurnRecoveryCapacity,
                        TURN_RECOVERY_CAPACITY,
                        Some((charges, 2, MAX_TURN_DELIVERY_OBLIGATIONS)),
                    );
                    if let Some(recovery) = next_delivery_recovery(recovery_maps().flatten()) {
                        if let Some(details) = failure.details.as_mut() {
                            details["recovery"] = recovery;
                        }
                        failure.safe_next_actions = vec![RECOVER_TURN_EVIDENCE.into()];
                    } else {
                        failure.safe_next_actions = vec![SETTLE_TURN_INFLIGHT.into()];
                    }
                    return Err(failure);
                }
            }
        }
        let metrics = admission.cells.get_mut(cell_id.as_str()).ok_or_else(cell_closed)?;
        // Each in-flight callback can produce at most one owner-drained
        // continuation, including arrivals that finish before the next yield.
        // Reserve headroom before dispatch; a recorded receipt is never dropped.
        // How many run at once is the launch queue's business: several launches can pass it
        // before the first of them arrives here.
        let (running, retained) = self.running_and_retained(cell_id, metrics);
        let pending = running.saturating_add(retained);
        if pending >= delegate::MAX_PENDING_CONTINUATIONS_PER_CELL {
            return Err(Self::packet_admission_refusal(
                AdmissionRefusal::CellContinuationCapacity,
                CONTINUATION_CAPACITY,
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
                AdmissionRefusal::PacketRecoveryMetadataCapacity,
                RECOVERY_METADATA_CAPACITY,
                Some((metrics.recovery_metadata_bytes, bytes, MAX_PACKET_RECOVERY_METADATA_BYTES)),
            ));
        }
        let ordinal = metrics.next_nested_ordinal;
        metrics.next_nested_ordinal = metrics.next_nested_ordinal.saturating_add(1);
        metrics.first_call_at.get_or_insert_with(std::time::SystemTime::now);
        metrics.recovery_metadata_bytes = total;
        metrics.pending_calls.insert(
            ordinal,
            PendingNestedCall {
                continuation_reserved: true,
                metadata_bytes: bytes,
                inline_bytes: 0,
                identity: serde_json::json!({
                    "call_id": call_id, "tool_name": name,
                    "parent_call_id": parent_call_id, "cell_id": cell_id.as_str(),
                    "runtime_tool_call_id": runtime_tool_call_id,
                }),
                dispatch,
                last_observation: None,
            },
        );
        Ok((ordinal, recovery_only))
    }

    pub(super) fn try_record_inline_packet_recovery(
        &self,
        cell_id: &CellId,
        ordinal: usize,
        result: InlineResult<'_>,
        recovery: impl FnOnce() -> JsonValue,
    ) -> bool {
        let fits = |metrics: &CodeModePacketMetrics, bytes| {
            bytes <= MAX_INLINE_PACKET_RECOVERY_BYTES.saturating_sub(metrics.inline_recovery_bytes)
        };
        if !self.lock_packets()
            .metrics(cell_id.as_str())
            .is_some_and(|metrics| fits(metrics, result.bytes()))
        {
            return false;
        }
        // A result can be close to 1 MiB. Construct and charge the complete
        // candidate without holding the shared admission mutex.
        let Some((recovery, bytes)) = result.prepare(recovery()) else {
            return false;
        };
        let mut admission = self.lock_packets();
        let Some(metrics) = admission.metrics_mut(cell_id.as_str()) else {
            return false;
        };
        // A sibling can consume the space while the candidate is built.
        if !fits(metrics, bytes) {
            return false;
        }
        if let Some(pending) = metrics.pending_calls.get_mut(&ordinal) {
            pending.inline_bytes = bytes;
        } else if let Some(reserved) = metrics.unsettled_reservations.remove(&ordinal) {
            // Storage failed after the call had settled. As in
            // `complete_packet_call`, the inline charge replaces the reservation.
            metrics.recovery_metadata_bytes = metrics.recovery_metadata_bytes.saturating_sub(reserved);
        }
        metrics.inline_recovery_bytes += bytes;
        metrics.nested_recovery.insert(ordinal, recovery);
        true
    }

    pub(super) fn record_packet_recovery(&self, cell_id: &CellId, ordinal: usize, recovery: JsonValue) -> bool {
        let mut admission = self.lock_packets();
        if let Some(metrics) = admission.metrics_mut(cell_id.as_str()) {
            metrics.nested_recovery.insert(ordinal, recovery);
            if let Some(reserved) = metrics.unsettled_reservations.remove(&ordinal) {
                metrics.charge_settled_metadata(ordinal, reserved);
            }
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
        nested_result: Option<(CodeModeNestedResultEvidence, Option<String>)>,
        required_terminal: Option<(RequiredToolTerminalCause, String)>,
    ) {
        let mut admission = self.lock_packets();
        let Some(metrics) = admission.metrics_mut(cell_id.as_str()) else {
            return;
        };
        let mut reserved = None;
        if let Some(pending) = metrics.pending_calls.remove(&ordinal) {
            // Inline recovery is charged to the aggregate inline budget.
            // Only non-inline retention still needs a descriptor charge.
            if pending.inline_bytes != 0 {
                metrics.recovery_metadata_bytes =
                    metrics.recovery_metadata_bytes.saturating_sub(pending.metadata_bytes);
            } else {
                reserved = Some(pending.metadata_bytes);
            }
            let settled = &mut metrics.settled_calls;
            if settled_without_effects {
                settled.without_effects += 1;
            } else if let Some(name) = pending.identity["tool_name"].as_str() {
                settled.with_possible_effects.push(name.to_owned());
            }
            // A call without a result was refused.
            settled.any_failed |= nested_result.as_ref().is_none_or(|(result, _)| result.failed);
            let mut entry = pending.identity;
            let (observation, completed) = pending.dispatch.completed_packet_observation();
            entry["execution"] = observation;
            if settled_without_effects {
                entry["effects"] = serde_json::json!(codex_protocol::tool_failure::ToolEffectsState::None);
            }
            // An ordinary settled result is already the terminal receipt.
            // Close a previously reported live state once, without echoing
            // every successful nested result into a second notification.
            if pending.last_observation.is_some() || !completed {
                metrics.settled_call_transitions.push(entry);
            }
        }
        metrics.delivery_blocked |= required_terminal.is_some() || !post_tool_use_feedback.is_empty();
        if let Some((result, _)) = &nested_result {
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
        if let Some((mut nested_result, unobserved)) = nested_result {
            // Yield must drain the callback and its cancelled-wait notice together.
            if let Some(text) = unobserved {
                if metrics.unobserved_settlements.len() < MAX_UNOBSERVED_SETTLEMENTS {
                    metrics.unobserved_settlements.push(FunctionCallOutputContentItem::InputText { text });
                } else {
                    metrics.omitted_unobserved_settlement_count =
                        metrics.omitted_unobserved_settlement_count.saturating_add(1);
                }
            }
            // Unlike a hook failure, advisory evidence must not turn a
            // successful, potentially already corrected edit into a failed cell.
            if let Some(text) = nested_result.patch_advisory.take() {
                metrics.post_tool_use_feedback.push(FunctionCallOutputContentItem::InputText { text });
            }
            metrics.returned_failures.extend(nested_result.returned_failure.take());
            metrics.plan_notes.extend(nested_result.plan_notes.take());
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
        if let Some(reserved) = reserved {
            metrics.charge_settled_metadata(ordinal, reserved);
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
