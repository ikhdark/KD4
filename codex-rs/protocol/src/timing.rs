//! Same-process occurrence clock and bounded turn activity evidence.
//!
//! Offsets are comparable only when clock-domain IDs match. They are not Unix
//! timestamps, provider clocks, or evidence of task acceptance/client rendering.
//!
//! `profile` defines [`crate::protocol::TurnTiming`] and its supporting wire types.
//! `codex-turn-timing` captures per-turn state. The `observations` and
//! `client_probe` journals here use the shared process clock.

mod activity_timeline;
pub mod client_probe;
mod dependency_graph;
pub mod observations;
mod process_clock;
pub(crate) mod profile;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;
pub use activity_timeline::TurnTimingActivityInterval;
pub use activity_timeline::TurnTimingActivitySummary;
pub use activity_timeline::TurnTimingBlockingCategory;
pub use activity_timeline::TurnTimingBlockingEvidence;
pub use activity_timeline::TurnTimingBlockingInterval;
pub use activity_timeline::TurnTimingDependencyEdge;
pub use activity_timeline::TurnTimingTimeline;
pub use dependency_graph::TurnTimingDependencyGraph;
pub use dependency_graph::TurnTimingDependencyNode;
pub use dependency_graph::TurnTimingDependencyNodeKind;
pub use process_clock::process_clock_domain_id;
pub use process_clock::process_monotonic_ns;
pub use process_clock::process_monotonic_ns_at;

#[derive(Debug, Clone, Copy, PartialEq, Eq, strum_macros::VariantArray)]
pub enum ModelAttemptOutcome {
    Success,
    Failed,
    Cancelled,
}

impl ModelAttemptOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn from_wire(value: &str) -> Option<Self> {
        <Self as strum::VariantArray>::VARIANTS
            .iter()
            .copied()
            .find(|outcome| outcome.as_str() == value)
    }
}

/// Local or provider input minus the logical prompt categories, clamped only
/// after subtraction so that large, nearly equal totals retain their difference.
pub fn prompt_token_residual(input: impl Into<i128>, logical_total: u64) -> i64 {
    input
        .into()
        .saturating_sub(i128::from(logical_total))
        .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

/// Observed host queue costs, NOT provider compute or additive wall-clock time.
/// Sums include only enqueued/dequeued events; cancellation can censor a send
/// or leave events queued. Terminal receipt is independent of provider usage.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export_to = "v2/")]
pub struct ResponseQueueTiming {
    pub enqueued_events: u64,
    pub dequeued_events: u64,
    pub enqueue_wait_ns: u64,
    pub queue_residence_ns: u64,
    pub max_enqueue_wait_ns: u64,
    pub max_queue_residence_ns: u64,
    pub terminal_received: bool,
}
