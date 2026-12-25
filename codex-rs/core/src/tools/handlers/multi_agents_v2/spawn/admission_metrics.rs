//! Owns the telemetry of spawn admission.

use std::time::Instant;

use codex_agent_task_store::AssignmentKind;
use codex_otel::SessionTelemetry;

pub(in crate::tools::handlers::multi_agents_v2::spawn) enum SpawnLifecycle {
    Attempted,
    Reserved,
    ReservationRejected,
    Retained,
    ReservationReleased,
}

impl SpawnLifecycle {
    pub(in crate::tools::handlers::multi_agents_v2::spawn) fn record(self, telemetry: &SessionTelemetry, kind: AssignmentKind) {
        let outcome = match self {
            Self::Attempted => "attempted",
            Self::Reserved => "reserved",
            Self::ReservationRejected => "reservation_rejected",
            Self::Retained => "retained",
            Self::ReservationReleased => "reservation_released",
        };
        telemetry.counter(
            "codex.multi_agent.typed_spawn_lifecycle",
            1,
            &[("outcome", outcome), ("assignment_kind", kind.as_str())],
        );
    }
}

pub(in crate::tools::handlers::multi_agents_v2::spawn) struct TypedSpawnReservationMetric {
    session_telemetry: SessionTelemetry,
    assignment_kind: AssignmentKind,
    retained: bool,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::tools::handlers::multi_agents_v2::spawn) enum ReservationOutcome {
    FutureDropped,
    Reserved,
    Rejected,
}

pub(in crate::tools::handlers::multi_agents_v2::spawn) struct SpawnReservationObservation<'a> {
    turn: &'a crate::TurnContext,
    call_id: &'a str,
    started: Option<Instant>,
    pub(in crate::tools::handlers::multi_agents_v2::spawn) outcome: ReservationOutcome,
}

impl<'a> SpawnReservationObservation<'a> {
    pub(in crate::tools::handlers::multi_agents_v2::spawn) fn new(turn: &'a crate::TurnContext, call_id: &'a str) -> Self {
        Self {
            turn,
            call_id,
            started: turn.turn_timing_state.runtime_async_observations_enabled().then(Instant::now),
            outcome: ReservationOutcome::FutureDropped,
        }
    }
}

impl Drop for SpawnReservationObservation<'_> {
    fn drop(&mut self) {
        let Some(started) = self.started else { return };
        self.turn.turn_timing_state.observe_runtime_queued(
            "agent_spawn_reservation",
            self.call_id,
            serde_json::json!({
                "elapsed_ns": u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                "outcome": self.outcome,
            }),
        );
    }
}

impl TypedSpawnReservationMetric {
    pub(in crate::tools::handlers::multi_agents_v2::spawn) fn new(session_telemetry: SessionTelemetry, assignment_kind: AssignmentKind) -> Self {
        Self {
            session_telemetry,
            assignment_kind,
            retained: false,
        }
    }

    pub(in crate::tools::handlers::multi_agents_v2::spawn) fn mark_retained(&mut self) {
        self.retained = true;
        SpawnLifecycle::Retained.record(&self.session_telemetry, self.assignment_kind);
    }
}

impl Drop for TypedSpawnReservationMetric {
    fn drop(&mut self) {
        if !self.retained {
            SpawnLifecycle::ReservationReleased.record(&self.session_telemetry, self.assignment_kind);
        }
    }
}

pub(in crate::tools::handlers::multi_agents_v2::spawn) fn emit_admission_overlap_metrics(
    session_telemetry: &SessionTelemetry,
    overlaps: &codex_agent_task_store::AdmissionOverlapSummary,
) {
    let count = overlaps.benign_read_overlap_count;
    if count > 0 {
        session_telemetry.counter(
            "codex.multi_agent.admission_overlap",
            i64::from(count),
            &[("kind", "benign_read_read"), ("outcome", "admitted")],
        );
    }
}

pub(in crate::tools::handlers::multi_agents_v2::spawn) fn emit_admission_rejection_metric(session_telemetry: &SessionTelemetry) {
    session_telemetry.counter(
        "codex.multi_agent.admission",
        1,
        &[("outcome", "rejected"), ("reason", "other")],
    );
}
