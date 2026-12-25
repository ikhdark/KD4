//! Owns the wake stream page returned to a waiting root.

use chrono::DateTime;
use chrono::Utc;
use serde::Deserialize;
use serde::Serialize;

use crate::AssignmentId;
use crate::AttemptId;
use crate::WakeEventId;
use super::observation::ObservationKind;

pub const MAX_WAKE_EVENTS_PER_ROOT: usize = 256;

pub const MAX_WAKE_EVENTS_PER_READ: usize = 50;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WakeEvent {
    pub event_id: WakeEventId,
    pub assignment_id: AssignmentId,
    pub attempt_id: AttemptId,
    pub reason: ObservationKind,
    pub summary: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct WakeRead {
    #[serde(default)]
    pub status: WakeReadStatus,
    pub reason: Option<ObservationKind>,
    pub updated_agents: Vec<WakeEvent>,
    pub latest_event_id: Option<WakeEventId>,
    /// Events that fell out of the retained wake stream before this read.
    #[serde(default)]
    pub lost_to_retention_count: u64,
    /// Retained events after `latest_event_id` that did not fit in this page.
    #[serde(default)]
    pub remaining_count: u64,
    pub truncated_count: u64,
    pub timed_out: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WakeReadStatus {
    /// Status was absent from a response serialized by an older producer.
    #[default]
    Unknown,
    NoStream,
    Empty,
    EventsAvailable,
    TimedOut,
    Closed,
}
