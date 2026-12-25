//! Owns the runtime observation journal record with its delivery-origin naming.

use chrono::DateTime;
use chrono::Utc;
use serde::Deserialize;
use serde::Serialize;

use crate::AssignmentId;
use crate::AttemptId;
use crate::MutationEventId;
use crate::WakeEventId;

pub const DEFAULT_OBSERVATION_LIMIT: usize = 20;

pub const MAX_OBSERVATION_LIMIT: usize = 100;

task_wire_enum! {
    #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub enum ObservationKind {
        Accepted => "accepted",
        Starting => "starting",
        Reading => "reading",
        Editing => "editing",
        Reviewing => "reviewing",
        Validating => "validating",
        Blocked => "blocked",
        ToolCall => "tool_call",
        Mutation => "mutation",
        GateChanged => "gate_changed",
        ReceiptSealed => "receipt_sealed",
        /// Provisional evidence publication, never a receipt or terminal outcome.
        PartialResult => "partial_result",
        /// Host-only terminal diagnostics; does not modify acceptance or sealed receipts.
        HostCompletion => "host_completion",
        Completed => "completed",
        NeedsMain => "needs_main",
        Violated => "violated",
        Abandoned => "abandoned",
    }
}

impl ObservationKind {
    #[doc(hidden)]
    pub fn is_meaningful_progress(self) -> bool {
        matches!(
            self,
            Self::Reading
                | Self::Editing
                | Self::Reviewing
                | Self::Validating
                | Self::Blocked
                | Self::ToolCall
                | Self::Mutation
                | Self::GateChanged
                | Self::ReceiptSealed
                | Self::PartialResult
                | Self::Completed
                | Self::NeedsMain
                | Self::Violated
                | Self::Abandoned
        )
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RuntimeObservation {
    /// Host scheduling metadata, never an authored acceptance claim. Unknown
    /// future codes remain retrievable without inferring a successful result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_stop_cause: Option<String>,
    pub event_id: MutationEventId,
    pub wake_event_id: WakeEventId,
    pub assignment_id: AssignmentId,
    pub attempt_id: AttemptId,
    pub kind: ObservationKind,
    pub summary: String,
    pub call_id: Option<String>,
    pub created_at: DateTime<Utc>,
}

const PARENT_DELIVERY_SUFFIX: &str = ":parent-delivery";

pub(crate) const DELIVERY_RECOVERY_SUFFIXES: [&str; 2] = [PARENT_DELIVERY_SUFFIX, ":result-retention"];

pub fn parent_delivery_origin(turn_id: &str) -> String {
    format!("{turn_id}{PARENT_DELIVERY_SUFFIX}")
}

/// Delivery failures are not a newer execution terminal, including old retention keys.
pub fn delivery_recovery_turn(origin: &str) -> Option<&str> {
    DELIVERY_RECOVERY_SUFFIXES.iter().find_map(|suffix| origin.strip_suffix(*suffix))
}
