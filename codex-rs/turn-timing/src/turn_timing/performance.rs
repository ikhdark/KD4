//! Native observations on the existing turn clock, without a polling task.
//! Process accounting includes concurrent turns in this process, not children,
//! Desktop renderers, session-exclusive CPU, or evidence of contention.
use super::*;
use codex_protocol::timing::observations;
use serde_json::{Value, json};

const LIMIT: usize = 2048;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Capture {
    baseline: Option<ResourceSample>,
    latest: Option<ResourceSample>,
    connections: Vec<Value>,
    transport_phases: Vec<Value>,
    transport_intervals: Vec<Value>,
    actual_transport_intervals: u64,
    dropped_transport_intervals: u64,
    transport_observers: Vec<TransportObserverWindow>,
    sealed_transport_observers: Vec<Value>,
    dropped_transport_observers: u64,
    startup_dial: Option<Value>,
    dropped_connections: u64,
    dropped_transport_phases: u64,
    execution: Option<Value>,
    pub(super) cache_comparison_key: Option<String>,
}

#[derive(Clone, Debug)]
struct TransportObserverWindow {
    sampling_request_id: String,
    physical_attempt_id: String,
    health: Arc<codex_api::TransportObserverHealth>,
}

impl PartialEq for TransportObserverWindow {
    fn eq(&self, other: &Self) -> bool {
        self.sampling_request_id == other.sampling_request_id
            && self.physical_attempt_id == other.physical_attempt_id
            && Arc::ptr_eq(&self.health, &other.health)
    }
}

impl Eq for TransportObserverWindow {}

impl TransportObserverWindow {
    fn snapshot(&self) -> Value {
        json!({
            "samplingRequestId": self.sampling_request_id,
            "physicalAttemptId": self.physical_attempt_id,
            "delivery": codex_api::transport_observer_health_diagnostics(&self.health),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ResourceSample {
    at_ns: u128,
    lifetime: u64,
    cpu_100ns: u64,
    private_bytes: u64,
    read_bytes: u64,
    write_bytes: u64,
    processors: u32,
}

fn label(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty() && value.len() <= 256)
}

impl Capture {
    pub(super) fn start(&mut self) {
        self.baseline = sample_resources();
        self.latest = None;
        self.cache_comparison_key = label("CODEX_DIAGNOSTIC_CACHE_COMPARISON_KEY");
        if let (Some(cohort), Some(run), Some(state)) = (
            label("CODEX_DIAGNOSTIC_COHORT_ID"),
            label("CODEX_DIAGNOSTIC_RUN_ID"),
            label("CODEX_DIAGNOSTIC_PROCESS_STATE"),
        ) && matches!(
            state.as_str(),
            "fresh_process" | "initialized_process" | "reused_connection"
        ) {
            self.execution = Some(json!({"cohortId":cohort, "runId":run, "state":state,
                "basis":"explicit_runner_labels_not_inferred_from_timing"}));
        }
    }

    pub(super) fn finish(&mut self) {
        self.latest = sample_resources();
        self.sealed_transport_observers.extend(
            self.transport_observers.drain(..).map(|window| window.snapshot()),
        );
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
        let transport_observer_health = if self.transport_observers.is_empty() {
            self.sealed_transport_observers.clone()
        } else {
            self.transport_observers.iter().map(TransportObserverWindow::snapshot).collect()
        };
        json!({"schemaVersion":1, "clockDomainId":timeline.clock_domain_id,
            "observedThroughMs":timeline.duration_ns as f64 / 1e6,
            "connections":self.connections, "transportPhases":self.transport_phases,
            "transportIntervals":self.transport_intervals,
            "transportObserverHealth":{"windows":transport_observer_health,
                "droppedWindows":self.dropped_transport_observers,
                "scope":"registered_native_connector_windows_only"},
            "transportIntervalCapture":{"available":self.transport_intervals.iter().any(|row| row["available"].as_bool() == Some(true)),
                "actualCount":self.actual_transport_intervals,
                "retentionComplete":self.dropped_transport_intervals == 0 && self.actual_transport_intervals != u64::MAX,
                "scope":"explicit_connector_callbacks_only; no opaque-driver or provider inference"},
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
    pub fn record_transport_observer_health(
        &self,
        identity: (&str, &str),
        health: Arc<codex_api::TransportObserverHealth>,
    ) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() {
            return;
        }
        let capture = &mut state.measurements.performance;
        if capture.transport_observers.len() >= LIMIT {
            capture.dropped_transport_observers = capture.dropped_transport_observers.saturating_add(1);
            return;
        }
        capture.transport_observers.push(TransportObserverWindow {
            sampling_request_id: identity.0.to_owned(),
            physical_attempt_id: identity.1.to_owned(),
            health,
        });
    }

    pub fn record_transport_interval(&self, identity: (&str, &str), phase: &str,
        interval: (std::time::Instant, std::time::Instant), wire_bytes: Option<u64>, provenance: &str,
        connection_id: Option<u64>, connection_scoped: bool, outcome: &str) {
        let duration = interval.1.checked_duration_since(interval.0);
        let duration_ns = duration.and_then(|value| u64::try_from(value.as_nanos()).ok());
        let supported = matches!(phase, "dns_lookup" | "tcp_connect" | "tls_handshake" | "request_upload"
            | "response_download" | "tcp_round_trip" | "socket_read" | "socket_write" | "socket_capture_overflow"
            | "proxy_connect" | "websocket_upgrade");
        let started = codex_protocol::timing::process_monotonic_ns_at(interval.0)
            .and_then(|value| u64::try_from(value).ok());
        let completed = codex_protocol::timing::process_monotonic_ns_at(interval.1)
            .and_then(|value| u64::try_from(value).ok());
        let same_clock = self.clock.domain_id() == Some(codex_protocol::timing::process_clock_domain_id());
        let valid = same_clock && duration_ns.is_some() && interval.1 <= std::time::Instant::now() && supported
            && completed.zip(started).and_then(|(end, start)| end.checked_sub(start)) == duration_ns
            && !provenance.is_empty() && provenance.len() <= 256;
        let make_row = || json!({"samplingRequestId":identity.0, "physicalAttemptId":identity.1,
            "connectionId":connection_id, "connectionScoped":connection_scoped,
            "outcome":outcome,
            "phase":if supported {phase} else {"unsupported_connector_phase"},
            "clockDomainId":codex_protocol::timing::process_clock_domain_id(),
            "startedAtNs":started.filter(|_| valid), "completedAtNs":completed.filter(|_| valid),
            "durationNs":duration_ns.filter(|_| valid),
            "wireBytes":wire_bytes, "provenance":if provenance.len() <= 256 {provenance} else {"invalid_source_label"},
            "available":valid, "unavailableReason":(!valid).then_some(if same_clock {
                "invalid_connector_interval"
            } else {
                "turn_clock_not_process_monotonic"
            })});
        let journal_enabled = observations::enabled();
        let mut archive = detail_archive::ArchiveProducer::default();
        let mut state = self.state();
        let after_terminal = state.completed_snapshot.is_some();
        let scope = if journal_enabled { self.observation_scope.get() } else { None };
        let mut journal_row = None;
        if !after_terminal {
            let capture = &mut state.measurements.performance;
            capture.actual_transport_intervals = capture.actual_transport_intervals.saturating_add(1);
            if capture.transport_intervals.len() < LIMIT {
                let row = make_row();
                if scope.is_some() {
                    journal_row = Some(row.clone());
                }
                capture.transport_intervals.push(row);
            } else {
                capture.dropped_transport_intervals = capture.dropped_transport_intervals.saturating_add(1);
                state.archive_model_record(&mut archive, || {
                    let observation = make_row();
                    if scope.is_some() {
                        journal_row = Some(observation.clone());
                    }
                    detail_archive::ArchiveEvent::ModelTransportObservation {
                        observation_kind: "transport_interval",
                        observation,
                    }
                });
            }
        }
        drop(state);
        if let Some(scope) = scope {
            let row = journal_row.unwrap_or_else(make_row);
            let _ = observations::record("transport_interval", "", scope, identity.1,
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
        transport: &str,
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
            observation["firstTransportAttempt"] = json!({"transport":transport,
                "usedStartupDial":used_startup_dial, "connectionId":connection,
                "physicalAttemptId":attempt});
        }
    }

    /// The physical attempt identity comes from the same transport callback as
    /// dispatch. Preserve unavailable phases too; never fill them by residuals.
    pub fn record_transport_phase(
        &self,
        request: &str,
        attempt: &str,
        phase: &str,
        duration: Option<Duration>,
        wire_bytes: Option<u64>,
        provenance: &str,
        unavailable: Option<&str>,
    ) {
        let mut archive = detail_archive::ArchiveProducer::default();
        let mut state = self.state();
        if state.completed_snapshot.is_some() {
            return;
        }
        let capture = &mut state.measurements.performance;
        let make_row = || json!({"samplingRequestId":request, "physicalAttemptId":attempt,
            "phase":phase, "durationNs":duration.and_then(|duration| u64::try_from(duration.as_nanos()).ok()),
            "wireBytes":wire_bytes, "provenance":provenance, "unavailableReason":unavailable});
        if capture.transport_phases.len() < LIMIT {
            capture.transport_phases.push(make_row());
        } else {
            capture.dropped_transport_phases = capture.dropped_transport_phases.saturating_add(1);
            let observed_at_ns = codex_protocol::timing::process_monotonic_ns_at(std::time::Instant::now())
                .and_then(|at| u64::try_from(at).ok());
            state.archive_model_record(&mut archive, || {
                let mut observation = make_row();
                observation["observedAtNs"] = json!(observed_at_ns);
                observation["clockDomainId"] = json!(codex_protocol::timing::process_clock_domain_id());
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
        let start = codex_protocol::timing::process_monotonic_ns_at(started)
            .filter(|_| {
                self.clock.domain_id() == Some(codex_protocol::timing::process_clock_domain_id())
            })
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

#[cfg(not(windows))]
fn sample_resources() -> Option<ResourceSample> {
    None
}

#[cfg(windows)]
fn sample_resources() -> Option<ResourceSample> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::{
        GetActiveProcessorCount, GetCurrentProcess, GetProcessIoCounters, GetProcessTimes, IO_COUNTERS,
    };
    fn ticks(time: FILETIME) -> u64 {
        (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)
    }
    // All output buffers are correctly sized, initialized, and used only after
    // successful API returns. The current-process pseudo-handle is not closed.
    unsafe {
        let process = GetCurrentProcess();
        let mut created: FILETIME = std::mem::zeroed();
        let mut exited: FILETIME = std::mem::zeroed();
        let mut kernel: FILETIME = std::mem::zeroed();
        let mut user: FILETIME = std::mem::zeroed();
        let mut io: IO_COUNTERS = std::mem::zeroed();
        let mut memory: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        memory.cb = std::mem::size_of_val(&memory) as u32;
        if GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) == 0
            || GetProcessIoCounters(process, &mut io) == 0
            || GetProcessMemoryInfo(
                process,
                (&mut memory as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
                memory.cb,
            ) == 0
        {
            return None;
        }
        Some(ResourceSample {
            at_ns: codex_protocol::timing::process_monotonic_ns(),
            lifetime: ticks(created),
            cpu_100ns: ticks(kernel).checked_add(ticks(user))?,
            private_bytes: memory.PrivateUsage as u64,
            read_bytes: io.ReadTransferCount,
            write_bytes: io.WriteTransferCount,
            processors: GetActiveProcessorCount(u16::MAX),
        })
    }
}
