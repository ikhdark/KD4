//! Native observations on the existing turn clock, without a polling task.
//! Process accounting includes concurrent turns in this process, not children,
//! Desktop renderers, session-exclusive CPU, or evidence of contention.
mod process_resources;

use super::*;
use codex_api::DialInterval;
use codex_protocol::timing::observations;
use codex_protocol::timing::process_clock_domain_id;
use codex_protocol::timing::process_monotonic_ns_at;
use serde_json::{Value, json};
use process_resources::ResourceSample;
use process_resources::sample_resources;

const LIMIT: usize = 2048;

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum ProcessState {
    FreshProcess,
    InitializedProcess,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Capture {
    baseline: Option<ResourceSample>,
    latest: Option<ResourceSample>,
    connections: Vec<Value>,
    transport_phases: Vec<Value>,
    transport_intervals: Vec<Value>,
    dropped_transport_intervals: u64,
    startup_dial: Option<Value>,
    dropped_connections: u64,
    dropped_transport_phases: u64,
    execution: Option<Value>,
}

impl Capture {
    pub(super) fn start(&mut self) {
        self.baseline = sample_resources();
        self.latest = None;
        // The first turn a process starts pays its cold-start costs.
        static PROCESS_TURNS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let ordinal = PROCESS_TURNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        self.execution = Some(json!({"processId":std::process::id(), "processTurnOrdinal":ordinal,
            "state":if ordinal == 1 { ProcessState::FreshProcess } else { ProcessState::InitializedProcess },
            "basis":"process_turn_start_order"}));
    }

    pub(super) fn finish(&mut self) {
        self.latest = sample_resources();
    }

    /// The live view needs the retained transport observations, not process
    /// samples or the final wall-clock profile.
    pub(super) fn live_transport(&self) -> Value {
        json!({
            "schemaVersion": 1,
            "transportPhases": self.transport_phases,
            "transportIntervals": self.transport_intervals,
            "transportIntervalCapture": {"retentionComplete": self.dropped_transport_intervals == 0},
            "capture": {"droppedTransportPhases": self.dropped_transport_phases}
        })
    }

    pub(super) fn snapshot(&self, timeline: &codex_protocol::timing::TurnTimingTimeline) -> Value {
        let origin = u128::from(timeline.started_at_ns);
        let mut resources = Vec::new();
        if let (Some(a), Some(b)) = (&self.baseline, &self.latest)
            && a.lifetime == b.lifetime
            && a.processors == b.processors
            && a.processors > 0
            && let Some(interval) = b.at_ns.checked_sub(a.at_ns).filter(|value| *value > 0)
            && let Some(at) = b
                .at_ns
                .checked_sub(origin)
                .filter(|value| *value <= u128::from(timeline.duration_ns))
            && interval <= at
            && let (Some(cpu), Some(read), Some(write)) = (
                b.cpu_100ns.checked_sub(a.cpu_100ns),
                b.read_bytes.checked_sub(a.read_bytes),
                b.write_bytes.checked_sub(a.write_bytes),
            )
        {
            resources.push(json!({"id":"native-process-interval", "processLifetime":format!("{}:{}", std::process::id(), b.lifetime),
                "intervalMs":interval as f64 / 1e6, "atMs":at as f64 / 1e6,
                "cpuPercent":cpu as f64 * 100.0 * 100.0 / interval as f64 / f64::from(a.processors),
                "privateBytes":b.private_bytes, "readBytes":read, "writeBytes":write}));
        }
        json!({"schemaVersion":1, "clockDomainId":timeline.clock_domain_id,
            "observedThroughMs":timeline.duration_ns as f64 / 1e6,
            "connections":self.connections, "transportPhases":self.transport_phases,
            "transportIntervals":self.transport_intervals,
            "transportIntervalCapture":{
                "actualCount":(self.transport_intervals.len() as u64).saturating_add(self.dropped_transport_intervals),
                "retentionComplete":self.dropped_transport_intervals == 0,
                "scope":"websocket_dials_a_request_waited_for"},
            "startupDial":self.startup_dial,
            "resources":resources, "execution":self.execution,
            "capture":{"droppedConnections":self.dropped_connections,
                "droppedTransportPhases":self.dropped_transport_phases,
                "resourcesScope":"current_process_including_concurrent_turns_excluding_children_and_desktop",
                "resourceSampleAvailable":!resources.is_empty(),
                "complete":false,
                "scope":"instrumented_connection_and_transport_boundaries; no socket/provider/client inference"}})
    }
}

impl TurnTimingState {
    /// One phase of the dial that an attempt waited for. The phase belongs to
    /// the connection, which later requests share.
    pub fn record_dial_interval(&self, (request, attempt): (&str, &str), interval: &DialInterval) {
        let at_ns = |at| process_monotonic_ns_at(at).and_then(|at| u64::try_from(at).ok());
        let duration = interval.completed_at.saturating_duration_since(interval.started_at);
        let row = json!({"samplingRequestId":request, "physicalAttemptId":attempt,
            "connectionScoped":true, "outcome":interval.outcome.as_str(),
            "phase":interval.phase.as_str(), "clockDomainId":process_clock_domain_id(),
            "startedAtNs":at_ns(interval.started_at), "completedAtNs":at_ns(interval.completed_at),
            "durationNs":u64::try_from(duration.as_nanos()).ok(),
            "provenance":interval.phase.provenance()});
        let mut archive = detail_archive::ArchiveProducer::default();
        let mut state = self.state();
        let after_terminal = state.completed_snapshot.is_some();
        if !after_terminal {
            let capture = &mut state.measurements.performance;
            if capture.transport_intervals.len() < LIMIT {
                capture.transport_intervals.push(row.clone());
            } else {
                capture.dropped_transport_intervals = capture.dropped_transport_intervals.saturating_add(1);
                state.archive_model_record(&mut archive, || {
                    detail_archive::ArchiveEvent::ModelTransportObservation {
                        observation_kind: "transport_interval",
                        observation: row.clone(),
                    }
                });
            }
        }
        drop(state);
        if observations::enabled() && let Some(scope) = self.observation_scope.get() {
            let _ = observations::record("transport_interval", "", scope, attempt,
                json!({"interval":row, "after_terminal":after_terminal}));
        }
    }

    /// Selection is separate from transport entry: adopting a socket does not
    /// prove that it served a request. Missing observations remain unknown.
    pub fn record_startup_dial_outcome(&self, outcome: &str, hedge_started: bool) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() {
            return;
        }
        let observation = state.measurements.performance.startup_dial.get_or_insert_with(|| {
            json!({"outcome":null, "hedgeStarted":false, "firstTransportAttempt":null})
        });
        observation["outcome"] = json!(outcome);
        observation["hedgeStarted"] = json!(hedge_started
            || observation["hedgeStarted"].as_bool().unwrap_or(false));
    }

    /// Called only at the first non-warmup physical transport entry. This is
    /// local attempt evidence, not proof of successful send or provider receipt.
    pub fn record_startup_dial_transport_attempt(
        &self,
        used_startup_dial: bool,
        connection: Option<&str>,
        attempt: &str,
    ) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() {
            return;
        }
        let Some(observation) = state.measurements.performance.startup_dial.as_mut() else {
            return;
        };
        if observation["firstTransportAttempt"].is_null() {
            observation["firstTransportAttempt"] = json!({"usedStartupDial":used_startup_dial,
                "connectionId":connection, "physicalAttemptId":attempt});
        }
    }

    /// The physical attempt identity comes from the same transport callback as
    /// dispatch. Missing phases stay missing; never fill them by residuals.
    pub fn record_transport_phase(
        &self,
        (request, attempt): (&str, &str),
        phase: &str,
        duration: Duration,
        provenance: &str,
    ) {
        let mut archive = detail_archive::ArchiveProducer::default();
        let mut state = self.state();
        if state.completed_snapshot.is_some() {
            return;
        }
        let capture = &mut state.measurements.performance;
        let make_row = || json!({"samplingRequestId":request, "physicalAttemptId":attempt,
            "phase":phase, "durationNs":u64::try_from(duration.as_nanos()).ok(), "provenance":provenance});
        if capture.transport_phases.len() < LIMIT {
            capture.transport_phases.push(make_row());
        } else {
            capture.dropped_transport_phases = capture.dropped_transport_phases.saturating_add(1);
            let observed_at_ns = u64::try_from(codex_protocol::timing::process_monotonic_ns()).ok();
            state.archive_model_record(&mut archive, || {
                let mut observation = make_row();
                observation["observedAtNs"] = json!(observed_at_ns);
                observation["clockDomainId"] = json!(process_clock_domain_id());
                detail_archive::ArchiveEvent::ModelTransportObservation {
                    observation_kind: "transport_phase",
                    observation,
                }
            });
        }
    }

    pub fn record_connection_observation(
        &self,
        request: &str,
        attempt: &str,
        connection: &str,
        kind: &str,
        started: std::time::Instant,
        preconnect: Option<Value>,
    ) {
        let mut archive = detail_archive::ArchiveProducer::default();
        let mut state = self.state();
        if state.completed_snapshot.is_some() {
            return;
        }
        let start = process_monotonic_ns_at(started)
            .and_then(|at| at.checked_sub(state.started_sample?.time.monotonic_ns));
        let end = state.started_sample.and_then(|start| {
            self.clock
                .sample()
                .time
                .monotonic_ns
                .checked_sub(start.time.monotonic_ns)
        });
        let capture = &mut state.measurements.performance;
        let ordinal = (capture.connections.len() as u64).saturating_add(capture.dropped_connections);
        let make_row = || {
            let mut observation = json!({"id":format!("connection-{ordinal}"),
                "samplingRequestId":request, "physicalAttemptId":attempt, "connectionId":connection,
                "kind":kind, "startedMs":start.map(|at| at as f64 / 1e6),
                "completedMs":end.map(|at| at as f64 / 1e6)});
            if let Some(setup) = preconnect {
                // Absolute timestamps can predate this turn. The socket identity
                // connects the measurements; they are not a request's exclusive time.
                observation["preconnect"] = setup;
            }
            observation
        };
        if capture.connections.len() < LIMIT {
            capture.connections.push(make_row());
        } else {
            capture.dropped_connections = capture.dropped_connections.saturating_add(1);
            state.archive_model_record(&mut archive, || {
                detail_archive::ArchiveEvent::ModelTransportObservation {
                    observation_kind: "connection",
                    observation: make_row(),
                }
            });
        }
    }
}
