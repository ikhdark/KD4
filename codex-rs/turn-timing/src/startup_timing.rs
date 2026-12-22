use std::sync::Arc;
use std::sync::Mutex;
use std::time::Instant;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

mod status;
pub use status::{ExecutorStatus, PrewarmStatus};

const STARTUP_TIMING_SCHEMA_VERSION: u16 = 3;
const FIRST_TRANSPORT_BOUNDARY: &str = "first_client_transport_attempt_entry";

/// Debug timeline of one startup-path operation: `RUST_LOG=codex_startup_phase=debug`.
pub struct StartupPhaseLog {
    scope: &'static str,
    last: Instant,
}

impl StartupPhaseLog {
    pub fn start(scope: &'static str) -> Self {
        Self {
            scope,
            last: Instant::now(),
        }
    }

    /// Records the time since the previous mark as `phase`.
    pub fn mark(&mut self, phase: &'static str) {
        let now = Instant::now();
        tracing::debug!(
            target: "codex_startup_phase",
            scope = self.scope,
            phase,
            elapsed_us = now.duration_since(self.last).as_micros() as u64,
        );
        self.last = now;
    }

    /// Times one branch of a parallel join without moving the sequential mark.
    pub async fn observe_branch<F: std::future::Future>(
        &self,
        branch: &'static str,
        future: F,
    ) -> F::Output {
        let started = tracing::enabled!(target: "codex_startup_phase", tracing::Level::DEBUG)
            .then(Instant::now);
        let result = future.await;
        if let Some(started) = started {
            tracing::debug!(
                target: "codex_startup_phase",
                scope = self.scope,
                branch,
                elapsed_us = started.elapsed().as_micros() as u64,
            );
        }
        result
    }
}
const MAX_STARTUP_LIFECYCLE_EVENTS: u32 = 128;

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub struct ReleaseFacts {
    pub cause: &'static str,
    pub age_ms: Option<u64>,
    pub idle_ms: Option<u64>,
    pub observed_responses: Option<u64>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct StartupLifecycleEvent {
    version: u16,
    process_id: u32,
    clock_id: String,
    correlation_id: String,
    started_at_unix_ms: i64,
    sequence: u32,
    offset_ns: u64,
    kind: &'static str,
    connection_id: Option<String>,
    owner_id: Option<String>,
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    release: Option<ReleaseFacts>,
    physical_attempt_id: Option<String>,
    tool_preparation_active: bool,
}

/// Bounded startup observations, independent of the process log filter.
#[derive(Clone, Debug, serde::Serialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
pub enum StartupDiagnostic {
    Lifecycle(StartupLifecycleEvent),
    FirstTransportSnapshot {
        startup_timing_boundary: &'static str,
        #[serde(flatten)]
        snapshot: StartupTimingSnapshot,
    },
}

impl StartupLifecycleEvent {
    fn trace(&self) {
        // The event evaluates the JSON field only after its filter admits it.
        // This runs after releasing the timing mutex.
        tracing::trace!(
            target: "codex_core::session::turn",
            startup_lifecycle_json = %{
                let Ok(json) = serde_json::to_string(self) else {
                    return;
                };
                json
            },
            "startup transport lifecycle observation"
        );
    }
}

/// Travels with the actual transport, including transfer into the ordinary turn/cache.
/// Release observes ownership, not a server close or proof the socket was still healthy.
#[derive(Debug)]
pub struct StartupConnectionObservation {
    timing: Arc<StartupTimingState>,
    connection_id: String,
    owner_id: String,
    release_reason: &'static str,
    release: Option<ReleaseFacts>,
}

impl StartupConnectionObservation {
    pub fn connection_id(&self) -> &str {
        &self.connection_id
    }

    pub fn claimed(&self) {
        self.timing.record_lifecycle(
            "connection_claimed", Some(&self.connection_id), Some(&self.owner_id),
            Some("adopted_by_ordinary_turn"), None,
        );
    }

    pub fn release_with_facts(mut self, reason: &'static str, facts: ReleaseFacts) {
        self.release = Some(facts);
        self.release(reason);
    }

    pub fn release(mut self, reason: &'static str) {
        self.release_reason = reason;
    }
}

impl Drop for StartupConnectionObservation {
    fn drop(&mut self) {
        self.timing.record_lifecycle(
            "connection_released", Some(&self.connection_id), Some(&self.owner_id),
            Some(self.release_reason), self.release,
        );
    }
}

pub struct StartupToolPreparationGuard(Arc<StartupTimingState>);

impl Drop for StartupToolPreparationGuard {
    fn drop(&mut self) {
        let event = {
            let mut inner = self.0.inner();
            inner.tool_preparation_active = inner.tool_preparation_active.saturating_sub(1);
            inner.lifecycle_event(self.0.clock.sample(), "tools_preparation_ended", None, None, None, None, None)
        };
        if let Some(event) = event { event.trace(); }
    }
}

#[derive(Clone, Copy, Debug)]
struct ClockSample {
    monotonic_ns: u128,
    wall_unix_ms: i64,
}

#[derive(Debug)]
struct SystemStartupClock {
    origin: Instant,
}

impl Default for SystemStartupClock {
    fn default() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl SystemStartupClock {
    fn sample(&self) -> ClockSample {
        ClockSample {
            monotonic_ns: Instant::now()
                .saturating_duration_since(self.origin)
                .as_nanos(),
            wall_unix_ms: now_unix_timestamp_ms(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupPhase {
    TransportPreconnect,
    PrewarmPreparation,
    FirstTurnPrewarmWait,
    ExecutorReadiness,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct StartupPhaseTiming {
    #[serde(rename = "startup_session_initialization_ns")]
    pub session_initialization_ns: u128,
    #[serde(rename = "startup_transport_preconnect_ns")]
    pub transport_preconnect_ns: u128,
    #[serde(rename = "startup_prewarm_preparation_ns")]
    pub prewarm_preparation_ns: u128,
    /// Always zero: startup no longer sends a prewarm request. Kept because
    /// schema-3 consumers require `startup_prewarm_request_ns`.
    #[serde(rename = "startup_prewarm_request_ns")]
    pub prewarm_request_ns: u128,
    #[serde(rename = "startup_first_turn_wait_ns")]
    pub first_turn_prewarm_wait_ns: u128,
    #[serde(rename = "startup_executor_readiness_ns")]
    pub executor_readiness_ns: u128,
    #[serde(rename = "startup_preconnect_preparation_overlap_ns")]
    pub preconnect_preparation_overlap_ns: u128,
    #[serde(rename = "startup_preconnect_executor_overlap_ns")]
    pub preconnect_executor_overlap_ns: u128,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct StartupTimingSnapshot {
    #[serde(rename = "startup_timing_schema_version")]
    pub schema_version: u16,
    #[serde(rename = "startup_timing_correlation_id")]
    pub correlation_id: String,
    #[serde(rename = "startup_timing_started_at_unix_ms")]
    pub started_at_unix_ms: i64,
    #[serde(rename = "startup_timing_completed_at_unix_ms")]
    pub completed_at_unix_ms: i64,
    #[serde(rename = "startup_timing_duration_ns")]
    pub inclusive_duration_ns: u128,
    #[serde(rename = "startup_timing_profile_valid")]
    pub profile_valid: bool,
    #[serde(rename = "startup_prewarm_status")]
    pub prewarm_status: Option<String>,
    #[serde(rename = "startup_prewarm_cancel_requested")]
    pub prewarm_cancel_requested: bool,
    /// Aggregate of the initial selected environments, not process-manager allocation.
    #[serde(rename = "startup_executor_status")]
    pub executor_status: &'static str,
    #[serde(flatten)]
    pub phases: StartupPhaseTiming,
    #[serde(rename = "startup_timing_invalid_transition_count")]
    pub invalid_transition_count: u32,
    #[serde(rename = "startup_timing_clock_regression_count")]
    pub clock_regression_count: u32,
    #[serde(rename = "startup_timing_saturation_count")]
    pub saturation_count: u32,
}

impl StartupTimingSnapshot {
    pub fn trace_frozen_at_first_model_send(&self) {
        tracing::trace!(
            target: "codex_core::session::turn",
            startup_timing_schema_version = self.schema_version,
            startup_timing_boundary = FIRST_TRANSPORT_BOUNDARY,
            startup_timing_correlation_id = %self.correlation_id,
            startup_timing_started_at_unix_ms = self.started_at_unix_ms,
            startup_timing_completed_at_unix_ms = self.completed_at_unix_ms,
            startup_timing_duration_ns = self.inclusive_duration_ns,
            startup_timing_profile_valid = self.profile_valid,
            startup_prewarm_status = ?self.prewarm_status,
            startup_prewarm_cancel_requested = self.prewarm_cancel_requested,
            startup_executor_status = self.executor_status,
            startup_session_initialization_ns = self.phases.session_initialization_ns,
            startup_transport_preconnect_ns = self.phases.transport_preconnect_ns,
            startup_prewarm_preparation_ns = self.phases.prewarm_preparation_ns,
            startup_prewarm_request_ns = self.phases.prewarm_request_ns,
            startup_first_turn_wait_ns = self.phases.first_turn_prewarm_wait_ns,
            startup_executor_readiness_ns = self.phases.executor_readiness_ns,
            startup_preconnect_preparation_overlap_ns = self
                .phases
                .preconnect_preparation_overlap_ns,
            startup_preconnect_executor_overlap_ns = self.phases.preconnect_executor_overlap_ns,
            startup_timing_invalid_transition_count = self.invalid_transition_count,
            startup_timing_clock_regression_count = self.clock_regression_count,
            startup_timing_saturation_count = self.saturation_count,
            "startup timing snapshot frozen at first client transport attempt entry"
        );
    }
}

pub struct StartupTimingState {
    clock: SystemStartupClock,
    inner: Mutex<StartupTimingInner>,
}

impl std::fmt::Debug for StartupTimingState {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("StartupTimingState")
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct ActivePhases {
    transport_preconnect: u32,
    prewarm_preparation: u32,
    first_turn_prewarm_wait: u32,
    executor_readiness: u32,
}

#[derive(Debug)]
struct StartupTimingInner {
    correlation_id: String,
    lifecycle_clock_id: String,
    lifecycle_sequence: u32,
    diagnostics: Vec<StartupDiagnostic>,
    tool_preparation_active: u32,
    started: ClockSample,
    last_monotonic_ns: u128,
    session_initializing: bool,
    active: ActivePhases,
    phases: StartupPhaseTiming,
    prewarm_status: Option<PrewarmStatus>,
    prewarm_cancel_requested: bool,
    session_cancellation_observed: bool,
    executor_status: ExecutorStatus,
    invalid_transition_count: u32,
    clock_regression_count: u32,
    saturation_count: u32,
    completed_snapshot: Option<StartupTimingSnapshot>,
}

#[must_use]
pub struct StartupTimingGuard {
    timing: Arc<StartupTimingState>,
    phase: StartupPhase,
    active: bool,
}

impl StartupTimingState {
    pub fn new(correlation_id: String) -> Arc<Self> {
        let clock = SystemStartupClock::default();
        let started = clock.sample();
        Arc::new(Self {
            clock,
            inner: Mutex::new(StartupTimingInner {
                correlation_id,
                lifecycle_clock_id: uuid::Uuid::new_v4().to_string(),
                lifecycle_sequence: 0,
                diagnostics: Vec::new(),
                tool_preparation_active: 0,
                started,
                last_monotonic_ns: started.monotonic_ns,
                session_initializing: true,
                active: ActivePhases::default(),
                phases: StartupPhaseTiming::default(),
                prewarm_status: None,
                prewarm_cancel_requested: false,
                session_cancellation_observed: false,
                executor_status: ExecutorStatus::NotObserved,
                invalid_transition_count: 0,
                clock_regression_count: 0,
                saturation_count: 0,
                completed_snapshot: None,
            }),
        })
    }

    pub fn finish_session_initialization(&self) {
        let mut inner = self.inner();
        let sample = self.clock.sample();
        inner.advance(sample.monotonic_ns);
        if inner.completed_snapshot.is_some() || !inner.session_initializing {
            inner.invalid_transition();
            return;
        }
        inner.session_initializing = false;
    }

    pub fn begin_phase(self: &Arc<Self>, phase: StartupPhase) -> StartupTimingGuard {
        let active = {
            let mut inner = self.inner();
            let sample = self.clock.sample();
            inner.begin_phase(sample.monotonic_ns, phase)
        };
        StartupTimingGuard {
            timing: Arc::clone(self),
            phase,
            active,
        }
    }

    pub fn record_prewarm_status(&self, status: PrewarmStatus) {
        let mut inner = self.inner();
        if inner.completed_snapshot.is_none() && !inner.prewarm_cancel_requested {
            inner.prewarm_status = Some(status);
        }
    }

    /// Return observations after the caller's accepted append watermark.
    /// Reads do not retire records, so a failed append can retry the same prefix.
    pub fn diagnostics_since(&self, offset: usize) -> Vec<StartupDiagnostic> {
        self.inner().diagnostics.get(offset..).unwrap_or_default().to_vec()
    }

    fn record_lifecycle(
        &self,
        kind: &'static str,
        connection: Option<&str>,
        owner: Option<&str>,
        reason: Option<&str>,
        release: Option<ReleaseFacts>,
    ) {
        let event =
            self.inner()
                .lifecycle_event(self.clock.sample(), kind, connection, owner, reason, None, release);
        if let Some(event) = event {
            event.trace();
        }
    }

    pub fn begin_tool_preparation(self: &Arc<Self>) -> StartupToolPreparationGuard {
        let event = {
            let mut inner = self.inner();
            inner.tool_preparation_active = inner.tool_preparation_active.saturating_add(1);
            inner.lifecycle_event(self.clock.sample(), "tools_preparation_started", None, None, None, None, None)
        };
        if let Some(event) = event { event.trace(); }
        StartupToolPreparationGuard(Arc::clone(self))
    }

    pub fn observe_connection_ready(self: &Arc<Self>, speculative: bool) -> Option<StartupConnectionObservation> {
        let (connection_id, owner_id, event) = {
            let mut inner = self.inner();
            // The startup snapshot freezes durations, not later socket lifetimes.
            if inner.lifecycle_sequence > MAX_STARTUP_LIFECYCLE_EVENTS { return None; }
            let connection_id = uuid::Uuid::new_v4().to_string();
            let owner_id = uuid::Uuid::new_v4().to_string();
            let event = inner.lifecycle_event(self.clock.sample(), "connection_ready", Some(&connection_id), Some(&owner_id),
                Some(if speculative { "speculative" } else { "ordinary" }), None, None);
            (connection_id, owner_id, event)
        };
        if let Some(event) = event { event.trace(); }
        Some(StartupConnectionObservation { timing: Arc::clone(self), connection_id, owner_id, release: None, release_reason: "owner_dropped" })
    }

    /// Close router preparation at handoff without awaiting task cleanup.
    /// The transport dial has a separate owner and can still be in progress.
    pub fn cutoff_router_prewarm(&self, status: PrewarmStatus) {
        let mut inner = self.inner();
        if inner.completed_snapshot.is_some() || inner.prewarm_cancel_requested {
            return;
        }
        inner.advance(self.clock.sample().monotonic_ns);
        inner.prewarm_cancel_requested = true;
        inner.prewarm_status = Some(status);
        inner.active.prewarm_preparation = 0;
        let event = inner.lifecycle_event(self.clock.sample(), "cancellation_requested", None, None, Some(status.as_str()), None, None);
        drop(inner);
        if let Some(event) = event { event.trace(); }
    }

    /// Observe shutdown even when no transport attempt will freeze a snapshot.
    /// This is a cancellation request, not proof that cleanup has finished.
    pub fn record_session_cancellation(&self) {
        let event = {
            let mut inner = self.inner();
            if inner.session_cancellation_observed || inner.completed_snapshot.is_some() {
                return;
            }
            inner.session_cancellation_observed = true;
            inner.lifecycle_event(
                self.clock.sample(),
                "cancellation_requested",
                None,
                None,
                Some("session_shutdown"),
                None,
                None,
            )
        };
        if let Some(event) = event { event.trace(); }
    }

    pub fn record_executor_status(&self, status: ExecutorStatus) {
        let mut inner = self.inner();
        if inner.completed_snapshot.is_none() {
            inner.executor_status = status;
        }
    }

    /// Client transport-attempt entry is not proof of successful send or provider receipt.
    /// Speculative generate=false traffic must not call this boundary.
    pub fn freeze_at_first_transport_attempt(
        &self,
        connection_id: Option<&str>,
        transport: &str,
        attempt_id: Option<&str>,
    ) {
        let (snapshot, event) = {
            let mut inner = self.inner();
            if inner.completed_snapshot.is_some() {
                return;
            }
            let sample = self.clock.sample();
            let event = inner.lifecycle_event(
                sample,
                "first_transport_attempt",
                connection_id,
                None,
                Some(transport),
                attempt_id,
                None,
            );
            let snapshot = inner.complete(sample);
            inner.diagnostics.push(StartupDiagnostic::FirstTransportSnapshot {
                startup_timing_boundary: FIRST_TRANSPORT_BOUNDARY,
                snapshot: snapshot.clone(),
            });
            (snapshot, event)
        };
        if let Some(event) = event { event.trace(); }
        snapshot.trace_frozen_at_first_model_send();
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, StartupTimingInner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Drop for StartupTimingGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut inner = self.timing.inner();
        let sample = self.timing.clock.sample();
        inner.end_phase(sample.monotonic_ns, self.phase);
    }
}

impl StartupTimingInner {
    fn lifecycle_event(
        &mut self,
        sample: ClockSample,
        kind: &'static str,
        connection: Option<&str>,
        owner: Option<&str>,
        reason: Option<&str>,
        physical_attempt_id: Option<&str>,
        release: Option<ReleaseFacts>,
    ) -> Option<StartupLifecycleEvent> {
        // One explicit overflow marker; late cleanup remains observable after the frozen
        // duration snapshot, but cannot create an unbounded per-session event stream.
        if self.lifecycle_sequence > MAX_STARTUP_LIFECYCLE_EVENTS { return None; }
        let sequence = self.lifecycle_sequence;
        self.lifecycle_sequence += 1;
        let event = StartupLifecycleEvent {
            version: 1,
            process_id: std::process::id(),
            clock_id: self.lifecycle_clock_id.clone(),
            correlation_id: self.correlation_id.clone(),
            started_at_unix_ms: self.started.wall_unix_ms,
            sequence,
            offset_ns: u64::try_from(sample.monotonic_ns.saturating_sub(self.started.monotonic_ns)).unwrap_or(u64::MAX),
            kind: if sequence == MAX_STARTUP_LIFECYCLE_EVENTS { "overflow" } else { kind },
            connection_id: connection.map(str::to_owned),
            owner_id: owner.map(str::to_owned),
            reason: reason.map(str::to_owned),
            release,
            physical_attempt_id: physical_attempt_id.map(str::to_owned),
            tool_preparation_active: self.tool_preparation_active > 0,
        };
        self.diagnostics.push(StartupDiagnostic::Lifecycle(event.clone()));
        Some(event)
    }

    fn begin_phase(&mut self, now_ns: u128, phase: StartupPhase) -> bool {
        if self.completed_snapshot.is_some()
            || (self.prewarm_cancel_requested && phase == StartupPhase::PrewarmPreparation)
        {
            return false;
        }
        self.advance(now_ns);
        let counter = self.counter_mut(phase);
        if *counter == u32::MAX {
            self.saturation_count = self.saturation_count.saturating_add(1);
            return false;
        }
        *counter += 1;
        true
    }

    fn end_phase(&mut self, now_ns: u128, phase: StartupPhase) {
        if self.completed_snapshot.is_some()
            || (self.prewarm_cancel_requested && phase == StartupPhase::PrewarmPreparation)
        {
            return;
        }
        self.advance(now_ns);
        let counter = self.counter_mut(phase);
        if *counter == 0 {
            self.invalid_transition();
        } else {
            *counter -= 1;
        }
    }

    fn advance(&mut self, observed_now_ns: u128) {
        let now_ns = if observed_now_ns < self.last_monotonic_ns {
            self.clock_regression_count = self.clock_regression_count.saturating_add(1);
            self.last_monotonic_ns
        } else {
            observed_now_ns
        };
        let elapsed_ns = now_ns.saturating_sub(self.last_monotonic_ns);
        self.last_monotonic_ns = now_ns;
        if elapsed_ns == 0 {
            return;
        }

        if self.session_initializing {
            add_saturating(
                &mut self.phases.session_initialization_ns,
                elapsed_ns,
                &mut self.saturation_count,
            );
        }
        if self.active.transport_preconnect > 0 {
            add_saturating(
                &mut self.phases.transport_preconnect_ns,
                elapsed_ns,
                &mut self.saturation_count,
            );
        }
        if self.active.prewarm_preparation > 0 {
            add_saturating(
                &mut self.phases.prewarm_preparation_ns,
                elapsed_ns,
                &mut self.saturation_count,
            );
        }
        if self.active.first_turn_prewarm_wait > 0 {
            add_saturating(
                &mut self.phases.first_turn_prewarm_wait_ns,
                elapsed_ns,
                &mut self.saturation_count,
            );
        }
        if self.active.executor_readiness > 0 {
            add_saturating(
                &mut self.phases.executor_readiness_ns,
                elapsed_ns,
                &mut self.saturation_count,
            );
        }
        if self.active.transport_preconnect > 0 && self.active.prewarm_preparation > 0 {
            add_saturating(
                &mut self.phases.preconnect_preparation_overlap_ns,
                elapsed_ns,
                &mut self.saturation_count,
            );
        }
        if self.active.transport_preconnect > 0 && self.active.executor_readiness > 0 {
            add_saturating(
                &mut self.phases.preconnect_executor_overlap_ns,
                elapsed_ns,
                &mut self.saturation_count,
            );
        }
    }

    fn complete(&mut self, sample: ClockSample) -> StartupTimingSnapshot {
        if let Some(snapshot) = &self.completed_snapshot {
            return snapshot.clone();
        }
        self.advance(sample.monotonic_ns);
        if self.session_initializing {
            self.invalid_transition();
            self.session_initializing = false;
        }
        // Mandatory pre-turn compaction can enter the transport before the
        // regular-turn prewarm handoff. Observe unfinished speculative work
        // truthfully at this cutoff; only unfinished required work is invalid.
        let speculative_active =
            self.active.transport_preconnect > 0 || self.active.prewarm_preparation > 0;
        if self.active.first_turn_prewarm_wait > 0 || self.active.executor_readiness > 0 {
            self.invalid_transition();
        }
        let snapshot = StartupTimingSnapshot {
            schema_version: STARTUP_TIMING_SCHEMA_VERSION,
            correlation_id: self.correlation_id.clone(),
            started_at_unix_ms: self.started.wall_unix_ms,
            completed_at_unix_ms: sample.wall_unix_ms,
            inclusive_duration_ns: self
                .last_monotonic_ns
                .saturating_sub(self.started.monotonic_ns),
            profile_valid: self.invalid_transition_count == 0
                && self.clock_regression_count == 0
                && self.saturation_count == 0,
            prewarm_status: if speculative_active && !self.prewarm_cancel_requested {
                Some(PrewarmStatus::InProgressAtCutoff)
            } else {
                self.prewarm_status
            }.map(|status| status.as_str().to_owned()),
            prewarm_cancel_requested: self.prewarm_cancel_requested,
            executor_status: self.executor_status.as_str(),
            phases: self.phases.clone(),
            invalid_transition_count: self.invalid_transition_count,
            clock_regression_count: self.clock_regression_count,
            saturation_count: self.saturation_count,
        };
        self.completed_snapshot = Some(snapshot.clone());
        snapshot
    }

    fn counter_mut(&mut self, phase: StartupPhase) -> &mut u32 {
        match phase {
            StartupPhase::TransportPreconnect => &mut self.active.transport_preconnect,
            StartupPhase::PrewarmPreparation => &mut self.active.prewarm_preparation,
            StartupPhase::FirstTurnPrewarmWait => &mut self.active.first_turn_prewarm_wait,
            StartupPhase::ExecutorReadiness => &mut self.active.executor_readiness,
        }
    }

    fn invalid_transition(&mut self) {
        self.invalid_transition_count = self.invalid_transition_count.saturating_add(1);
    }
}

fn add_saturating(target: &mut u128, elapsed_ns: u128, saturation_count: &mut u32) {
    let (value, saturated) = target.overflowing_add(elapsed_ns);
    if saturated {
        *target = u128::MAX;
        *saturation_count = saturation_count.saturating_add(1);
    } else {
        *target = value;
    }
}

fn now_unix_timestamp_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(i64::MAX)
}
