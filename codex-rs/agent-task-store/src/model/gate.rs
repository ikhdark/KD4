//! Owns the gate record with its kind and status.

use chrono::DateTime;
use chrono::Utc;
use serde::Deserialize;
use serde::Serialize;

use crate::AssignmentId;
use crate::AttemptId;

task_wire_enum! {
    #[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
    pub enum GateKind {
        Review => "review",
        Verification => "verification",
    }
}

impl std::fmt::Display for GateKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{}",
            serde_json::to_value(self).unwrap_or_default()
        )
    }
}

task_wire_enum! {
    #[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
    pub enum GateStatus {
        Pending => "pending",
        Passed => "passed",
        ChangesRequested => "changes_requested",
        Failed => "failed",
        Waived => "waived",
    }
}

impl GateStatus {
    pub(crate) const REJECTED: [Self; 2] = [Self::Failed, Self::ChangesRequested];

    pub fn is_sealed(self) -> bool {
        self != Self::Pending
    }

    pub(crate) fn is_rejected(self) -> bool {
        Self::REJECTED.contains(&self)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AgentGate {
    pub assignment_id: AssignmentId,
    pub kind: GateKind,
    pub status: GateStatus,
    /// Only a root verdict recorded after this immutable receipt was sealed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_receipt_attempt_id: Option<AttemptId>,
    pub reason: String,
    pub waiver_reason: Option<String>,
    pub updated_at: DateTime<Utc>,
    pub sealed_at: Option<DateTime<Utc>>,
}
