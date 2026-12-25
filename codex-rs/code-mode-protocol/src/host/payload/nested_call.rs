//! Owns the V1 wire form of a nested tool call.

use std::time::Duration;
use std::time::Instant;

use serde::Deserialize;
use serde::Serialize;
use serde_json::Value as JsonValue;

use crate::CodeModeNestedToolCall;
use crate::SharedMonotonicNanos;
use crate::shared_monotonic_now;
use super::WireCellId;
use super::super::WireToolKind;
use super::super::WireToolName;

/// A nested tool invocation sent over the V1 host connection.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WireNestedToolCall {
    pub cell_id: WireCellId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_tool_call_id: Option<String>,
    pub runtime_tool_call_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub causal_predecessors: Option<Vec<String>>,
    #[serde(default)]
    pub buffered_output_bytes: usize,
    pub tool_name: WireToolName,
    pub tool_kind: WireToolKind,
    /// Omit absent input; a present null remains an explicit tool argument.
    /// Both peers must preserve presence: legacy senders encoded absent input
    /// as null, which cannot be distinguished from an explicit null on receipt.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::runtime::deserialize_present_input"
    )]
    pub input: Option<JsonValue>,
    /// The wrapper deadline as a reading of the machine-wide monotonic clock.
    ///
    /// Both peers run on one machine and read one monotonic source, so the
    /// receiver recovers the sender's own deadline by measuring the offset
    /// against that source at receipt. A wall-clock adjustment in between
    /// cannot move it, and transit time is charged to the budget rather than
    /// refunded. Absent when the platform exposes no shared source, or when the
    /// sending peer predates this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_shared_monotonic_nanos: Option<SharedMonotonicNanos>,
    /// Budget left when the call was sent, used only when no shared monotonic
    /// source is available.
    ///
    /// This deliberately does **not** preserve the original budget: it is
    /// charged from receipt, so transit time goes uncharged and the receiver
    /// may observe slightly longer than the sender's wrapper allows. The
    /// wrapper's hard timeout remains the fallback there, and the reported
    /// cause still comes from whichever origin recorded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_ms_at_send: Option<u64>,
}

impl From<CodeModeNestedToolCall> for WireNestedToolCall {
    fn from(value: CodeModeNestedToolCall) -> Self {
        let (deadline_shared_monotonic_nanos, remaining_ms_at_send) = value
            .nested_deadline
            .map(encode_nested_deadline)
            .unwrap_or((None, None));
        Self {
            cell_id: value.cell_id.into(),
            parent_tool_call_id: value.parent_tool_call_id,
            runtime_tool_call_id: value.runtime_tool_call_id,
            causal_predecessors: value.causal_predecessors,
            buffered_output_bytes: value.buffered_output_bytes,
            tool_name: value.tool_name.into(),
            tool_kind: value.tool_kind.into(),
            input: value.input,
            deadline_shared_monotonic_nanos,
            remaining_ms_at_send,
        }
    }
}

impl From<WireNestedToolCall> for CodeModeNestedToolCall {
    fn from(value: WireNestedToolCall) -> Self {
        Self {
            cell_id: value.cell_id.into(),
            parent_tool_call_id: value.parent_tool_call_id,
            runtime_tool_call_id: value.runtime_tool_call_id,
            causal_predecessors: value.causal_predecessors,
            buffered_output_bytes: value.buffered_output_bytes,
            tool_name: value.tool_name.into(),
            tool_kind: value.tool_kind.into(),
            input: value.input,
            nested_deadline: decode_nested_deadline(
                value.deadline_shared_monotonic_nanos,
                value.remaining_ms_at_send,
            ),
        }
    }
}

/// Renders a local deadline for transport. Prefers the shared monotonic
/// timeline; the remaining-duration form is only a fallback.
fn encode_nested_deadline(deadline: Instant) -> (Option<SharedMonotonicNanos>, Option<u64>) {
    let pair = bounded_clock_pair(Instant::now, shared_monotonic_now);
    let now = pair.map_or_else(Instant::now, |(now, _)| now);
    let remaining = deadline.saturating_duration_since(now);
    let remaining_ms = u64::try_from(remaining.as_millis()).ok();
    let Some((_, now_nanos)) = pair else {
        return (None, remaining_ms);
    };
    let deadline_nanos = u64::try_from(remaining.as_nanos())
        .ok()
        .and_then(|remaining_nanos| now_nanos.checked_add(remaining_nanos));
    // Always send the fallback too: the receiving peer may be on a platform or
    // build without a shared source even when this one has it.
    (deadline_nanos, remaining_ms)
}

/// Recovers the sender's deadline on this process's own clock.
///
/// The monotonic path charges transit time to the budget. The fallback path
/// does not, and is documented as not preserving the original budget.
fn decode_nested_deadline(
    deadline_shared_monotonic_nanos: Option<SharedMonotonicNanos>,
    remaining_ms_at_send: Option<u64>,
) -> Option<Instant> {
    if let Some(deadline_nanos) = deadline_shared_monotonic_nanos
        && let Some((now, now_nanos)) = bounded_clock_pair(Instant::now, shared_monotonic_now)
    {
        return now.checked_add(Duration::from_nanos(deadline_nanos.saturating_sub(now_nanos)));
    }
    remaining_ms_at_send.and_then(|remaining_ms| Instant::now().checked_add(Duration::from_millis(remaining_ms)))
}

/// Uses the already-shared machine monotonic domain. No receive-relative
/// fallback is admissible for causal evidence.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct WireNestedParentJoin {
    suspended_ns: SharedMonotonicNanos,
    resumed_ns: SharedMonotonicNanos,
}

impl WireNestedParentJoin {
    pub fn from_local(suspended: Instant, resumed: Instant) -> Option<Self> {
        let (now, shared) = bounded_clock_pair(Instant::now, shared_monotonic_now)?;
        if !(suspended < resumed && resumed <= now) {
            return None;
        }
        let translate = |at| {
            shared.checked_sub(u64::try_from(now.checked_duration_since(at)?.as_nanos()).ok()?)
        };
        let (suspended_ns, resumed_ns) = (translate(suspended)?, translate(resumed)?);
        Some(Self { suspended_ns, resumed_ns })
    }

    pub fn to_local(&self) -> Option<(Instant, Instant)> {
        let (now, shared) = bounded_clock_pair(Instant::now, shared_monotonic_now)?;
        if !(self.suspended_ns < self.resumed_ns && self.resumed_ns <= shared) {
            return None;
        }
        Some((
            now.checked_sub(Duration::from_nanos(shared - self.suspended_ns))?,
            now.checked_sub(Duration::from_nanos(shared - self.resumed_ns))?,
        ))
    }
}

fn bounded_clock_pair(
    mut local_now: impl FnMut() -> Instant,
    mut shared_now: impl FnMut() -> Option<SharedMonotonicNanos>,
) -> Option<(Instant, SharedMonotonicNanos)> {
    // Bound sampling skew rather than translating scheduler pauses into drift.
    // After bounded retries, explicitly use the non-preserving fallback.
    for _ in 0..8 {
        let before = local_now();
        let shared = shared_now()?;
        let after = local_now();
        let skew = after.saturating_duration_since(before);
        if skew <= Duration::from_millis(1) {
            return Some((before + skew / 2, shared));
        }
    }
    None
}
