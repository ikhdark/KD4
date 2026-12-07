//! Tool dispatch timing and process-lifecycle observations for ordinary rollouts.

use std::future::Future;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU32;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::time::Instant;

use crate::turn_timing::TurnTimingState;
use codex_protocol::protocol::SamplingGenerationId;
use codex_protocol::protocol::ToolExecutionId;
use codex_protocol::protocol::ToolLifecycleBoundary;
use codex_protocol::protocol::ToolLifecycleTimerWait;
use codex_protocol::protocol::TurnTimingToolDurationsNs;
use codex_protocol::protocol::TurnTimingToolLifecycleEvent;

static NEXT_TOOL_EXECUTION_ID: AtomicU64 = AtomicU64::new(1);

// Keep the first 63 invocations and one rolling invocation (at most 128 edges).
const MAX_RETAINED_HANDLER_INVOCATIONS: u32 = 64;

/// Adjacent re-arms of the same wait are folded into one retained record.
/// `sequence` is the ordinal of the latest wake that record covers. Once a
/// distinct wake is omitted, keep the exact retained prefix and count every
/// later wake as omitted rather than folding across the gap.
pub fn push_bounded_timer_wait(
    waits: &mut Vec<ToolLifecycleTimerWait>,
    omitted_count: &mut u32,
    mut wait: ToolLifecycleTimerWait,
) {
    const MAX_TIMER_WAIT_RECORDS: usize = 256;
    if *omitted_count == 0 {
        let sequence = waits
            .last()
            .map_or(1, |last| last.sequence.saturating_add(1));
        if let Some(last) = waits.last_mut()
            && last.wait_kind == wait.wait_kind
            && last.wake_reason == wait.wake_reason
            && last.requested_timeout_ms == wait.requested_timeout_ms
            && last.effective_timeout_ms == wait.effective_timeout_ms
            && last.deadline_at_ms == wait.deadline_at_ms
        {
            last.sequence = sequence;
            return;
        }
        if waits.len() < MAX_TIMER_WAIT_RECORDS {
            wait.sequence = sequence;
            waits.push(wait);
            return;
        }
    }
    *omitted_count = omitted_count.saturating_add(1);
}

#[derive(Debug, Default)]
struct TimerWaitHistory {
    waits: Vec<ToolLifecycleTimerWait>,
    omitted_count: u32,
}

#[derive(Debug, Clone, Copy, Default)]
struct HandlerTiming {
    first_entry: Option<Instant>,
    active_entry: Option<Instant>,
    final_exit: Option<Instant>,
    completed_duration: Duration,
    entries: u32,
}

#[derive(Debug, Clone, Copy, Default)]
struct PhaseTiming {
    last_handler_entries: Option<u32>,
    duration: Option<Duration>,
}

impl PhaseTiming {
    fn record(&mut self, handler_entries: u32, duration: Duration) {
        // Some phases publish a fallback observation later in the same
        // invocation. Keep the original, then accept a new invocation's phase.
        if self.last_handler_entries != Some(handler_entries) {
            self.last_handler_entries = Some(handler_entries);
            self.duration = Some(self.duration.unwrap_or_default().saturating_add(duration));
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct ToolPhaseTimings {
    authorization_state_coordination: PhaseTiming,
    workspace_evidence_before: PhaseTiming,
    workspace_evidence_after: PhaseTiming,
    pre_tool_hook: PhaseTiming,
    post_tool_hook: PhaseTiming,
    output_projection: PhaseTiming,
    history_persistence: PhaseTiming,
}

// The rolling handler pair sits outside the stable event prefix. Indices
// into that prefix preserve observation order even for equal millisecond stamps.
#[derive(Debug)]
struct HandlerLifecycleTail {
    entry: (usize, TurnTimingToolLifecycleEvent),
    exit: Option<(usize, TurnTimingToolLifecycleEvent)>,
}

#[derive(Debug, Default)]
struct ToolLifecycleTrace {
    events: Vec<TurnTimingToolLifecycleEvent>,
    handler_tail: Option<HandlerLifecycleTail>,
    handler_lifecycle_events_omitted_count: u32,
    open_gate_boundaries: [bool; 4],
    // A recorded start can be a bypass or an uncontended acquisition.
    owned_live_gates: [bool; 4],
    relay_queued: bool,
    relay_delivered_at: Option<Instant>,
    relay_delivered_at_ns: Option<u64>,
    outcome: Option<&'static str>,
    handler: HandlerTiming,
    phases: ToolPhaseTimings,
    exec_process_spawned_at: Option<Instant>,
    exec_process_exited_at: Option<Instant>,
}

impl ToolLifecycleTrace {
    fn snapshot_events(&self) -> Vec<TurnTimingToolLifecycleEvent> {
        let Some(tail) = &self.handler_tail else {
            return self.events.clone();
        };
        let mut events = Vec::with_capacity(self.events.len() + 2);
        let (entry_index, entry) = &tail.entry;
        events.extend_from_slice(&self.events[..*entry_index]);
        events.push(entry.clone());
        let mut from = *entry_index;
        if let Some((exit_index, exit)) = &tail.exit {
            events.extend_from_slice(&self.events[from..*exit_index]);
            events.push(exit.clone());
            from = *exit_index;
        }
        events.extend_from_slice(&self.events[from..]);
        events
    }
}

tokio::task_local! {
    static ACTIVE_TOOL_DISPATCH_TIMING: Arc<ToolDispatchTiming>;
    static ACTIVE_TOOL_BLOCKING_TIMING: Arc<ToolDispatchTiming>;
}

#[derive(Debug, Clone, Default)]
pub struct ToolDispatchTimingSnapshot {
    pub execution_id: ToolExecutionId,
    pub sampling_generation_id: SamplingGenerationId,
    pub lifecycle_events: Vec<TurnTimingToolLifecycleEvent>,
    /// Handler edges omitted between the retained prefix and latest invocation.
    pub handler_lifecycle_events_omitted_count: u32,
    /// Actual relay-delivery offset in the turn's monotonic nanosecond domain.
    pub relay_delivered_at_ns: Option<u64>,
    pub timer_waits: Vec<ToolLifecycleTimerWait>,
    pub timer_waits_omitted_count: u32,
    pub duration_ns: TurnTimingToolDurationsNs,
    pub retry_count: u32,
    pub reentry_count: u32,
    pub outcome: Option<&'static str>,
    pub first_poll_at_ms: Option<u64>,
    pub item_to_first_poll_ms: Option<u64>,
    pub parallel_gate_wait_ms: Option<u64>,
    pub authorization_state_coordination_ms: Option<u64>,
    pub first_poll_to_handler_entry_ms: Option<u64>,
    pub handler_duration_ms: Option<u64>,
    pub workspace_evidence_before_ms: Option<u64>,
    pub workspace_evidence_before_cache_hit: Option<bool>,
    pub workspace_evidence_before_timed_out_git_dependencies: Vec<String>,
    pub workspace_evidence_after_ms: Option<u64>,
    pub pre_tool_hook_ms: Option<u64>,
    pub post_tool_hook_ms: Option<u64>,
    pub output_projection_ms: Option<u64>,
    pub history_persistence_ms: Option<u64>,
    pub output_collected_at_ms: Option<u64>,
    pub first_poll_to_output_collected_ms: Option<u64>,
    pub exec_request_to_spawn_ms: Option<u64>,
    pub exec_spawn_to_exit_ms: Option<u64>,
    pub exec_exit_to_delivery_ms: Option<u64>,
    pub exec_spawn_to_delivery_ms: Option<u64>,
    pub exec_process_alive_at_delivery: bool,
    pub exec_cleanup_state_observed: bool,
    pub exec_background_process_expected: bool,
    pub exec_running_process_after_cleanup: bool,
    pub post_handler_ms: Option<u64>,
    pub total_duration_ms: Option<u64>,
    pub parallel_gate_admitted: bool,
    pub eager: bool,
}

/// A tentative replay lease is not admission unless its result is selected.
/// Retain the observation, rather than sampling again after hash validation.
pub struct ToolDispatchGateAdmission {
    at: Instant,
    event: TurnTimingToolLifecycleEvent,
}

#[derive(Debug)]
pub struct ToolDispatchTiming {
    process_observations: Arc<codex_utils_pty::process_observation::ProcessStartRecorder>,
    turn_timing: Arc<TurnTimingState>,
    execution_id: ToolExecutionId,
    sampling_generation_id: SamplingGenerationId,
    lifecycle: StdMutex<ToolLifecycleTrace>,
    timer_waits: StdMutex<TimerWaitHistory>,
    retry_count: AtomicU32,
    reentry_count: AtomicU32,
    item_accepted_at: Instant,
    first_poll_at: OnceLock<Instant>,
    first_poll_at_ms: OnceLock<u64>,
    parallel_gate_admitted_at: OnceLock<Instant>,
    workspace_evidence_before_cache_hit: OnceLock<bool>,
    workspace_evidence_before_timed_out_git_dependencies: OnceLock<Vec<String>>,
    output_collected_at: OnceLock<(Instant, u64)>,
    exec_cleanup_state_recorded: AtomicBool,
    exec_background_process_expected: AtomicBool,
    exec_running_process_after_cleanup: AtomicBool,
    eager: bool,
}

impl ToolDispatchTiming {

    pub fn new_with_turn_clock(
        turn_timing: Arc<TurnTimingState>,
        item_accepted_at: Instant,
        eager: bool,
    ) -> Self {
        let execution_id = ToolExecutionId(format!(
            "tool-execution-{}",
            NEXT_TOOL_EXECUTION_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let sampling_generation_id = SamplingGenerationId(
            turn_timing.sampling_generation_id(),
        );
        let timing = Self {
            process_observations: Arc::default(),
            turn_timing,
            execution_id,
            sampling_generation_id,
            lifecycle: StdMutex::default(),
            timer_waits: StdMutex::default(),
            retry_count: AtomicU32::new(0),
            reentry_count: AtomicU32::new(0),
            item_accepted_at,
            first_poll_at: OnceLock::new(),
            first_poll_at_ms: OnceLock::new(),
            parallel_gate_admitted_at: OnceLock::new(),
            workspace_evidence_before_cache_hit: OnceLock::new(),
            workspace_evidence_before_timed_out_git_dependencies: OnceLock::new(),
            output_collected_at: OnceLock::new(),
            exec_cleanup_state_recorded: AtomicBool::new(false),
            exec_background_process_expected: AtomicBool::new(false),
            exec_running_process_after_cleanup: AtomicBool::new(false),
            eager,
        };
        timing.record_boundary(ToolLifecycleBoundary::RequestCreated);
        timing
    }

    pub fn execution_id(&self) -> &ToolExecutionId {
        &self.execution_id
    }

    pub fn sampling_generation_index(&self) -> Option<u32> {
        self.sampling_generation_id
            .0
            .strip_prefix("generation-")?
            .parse()
            .ok()
    }

    pub fn turn_timing_state(&self) -> Option<Arc<TurnTimingState>> {
        Some(Arc::clone(&self.turn_timing))
    }

    pub fn record_boundary(&self, boundary: ToolLifecycleBoundary) -> bool {
        self.record_boundary_with_live_gate(boundary, true)
    }

    /// Record both edges even for bypassed or uncontended acquisitions, without
    /// publishing a user-facing waiting phase for work that did not wait.
    pub fn record_boundary_with_live_gate(
        &self,
        boundary: ToolLifecycleBoundary,
        publish_live_gate: bool,
    ) -> bool {
        match boundary {
            ToolLifecycleBoundary::RelayEnqueue => return self.mark_relay_enqueue(),
            ToolLifecycleBoundary::RelayDelivery => {
                return self.mark_relay_delivery(&self.execution_id);
            }
            _ => {}
        }
        let mut lifecycle = self.lifecycle();
        self.record_boundary_locked(&mut lifecycle, boundary, publish_live_gate)
    }

    fn lifecycle(&self) -> std::sync::MutexGuard<'_, ToolLifecycleTrace> {
        self.lifecycle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lifecycle_event(&self, boundary: ToolLifecycleBoundary) -> TurnTimingToolLifecycleEvent {
        self.lifecycle_event_at_ms(boundary, self.turn_timing.monotonic_offset_ms())
    }

    fn lifecycle_event_at_ms(
        &self,
        boundary: ToolLifecycleBoundary,
        at_ms: u64,
    ) -> TurnTimingToolLifecycleEvent {
        TurnTimingToolLifecycleEvent {
            boundary,
            at_ms,
            context: self.turn_timing.lifecycle_context(),
            retry_count: self.retry_count.load(Ordering::Acquire),
            reentry_count: self.reentry_count.load(Ordering::Acquire),
        }
    }

    fn record_boundary_locked(
        &self,
        lifecycle: &mut ToolLifecycleTrace,
        boundary: ToolLifecycleBoundary,
        publish_live_gate: bool,
    ) -> bool {
        if lifecycle.events.iter().any(|event| event.boundary == boundary) {
            return false;
        }
        lifecycle.events.push(self.lifecycle_event(boundary));
        if let Some((gate, entering)) = live_gate_boundary(boundary) {
            lifecycle.open_gate_boundaries[gate] = entering;
            if entering {
                if publish_live_gate {
                    self.turn_timing.adjust_live_gate(gate, true);
                    lifecycle.owned_live_gates[gate] = true;
                }
            } else if std::mem::take(&mut lifecycle.owned_live_gates[gate]) {
                self.turn_timing.adjust_live_gate(gate, false);
            }
        }
        true
    }

    pub fn increment_retry_count(&self) -> u32 {
        self.retry_count.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn increment_reentry_count(&self) -> u32 {
        self.reentry_count.fetch_add(1, Ordering::AcqRel) + 1
    }

    pub fn record_timer_wait(&self, wait: ToolLifecycleTimerWait) {
        let mut history = self
            .timer_waits
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let TimerWaitHistory {
            waits,
            omitted_count,
        } = &mut *history;
        push_bounded_timer_wait(waits, omitted_count, wait);
    }

    pub fn deadline_after_ms(&self, timeout_ms: u64) -> Option<u64> {
        Some(self.turn_timing.monotonic_offset_ms().saturating_add(timeout_ms))
    }

    pub fn mark_first_poll(&self) {
        if self.first_poll_at.set(Instant::now()).is_ok() {
            let _ = self.first_poll_at_ms.set(self.turn_timing.monotonic_offset_ms());
        }
    }

    pub fn mark_parallel_gate_admitted(&self) {
        self.mark_captured_gate_admission(self.capture_gate_admission());
    }

    pub fn capture_gate_admission(&self) -> ToolDispatchGateAdmission {
        ToolDispatchGateAdmission {
            at: Instant::now(),
            event: self.lifecycle_event(ToolLifecycleBoundary::Admitted),
        }
    }

    pub fn mark_captured_gate_admission(&self, admission: ToolDispatchGateAdmission) {
        if self.parallel_gate_admitted_at.set(admission.at).is_ok() {
            self.lifecycle().events.push(admission.event);
        }
    }

    pub fn record_authorization_state_coordination(&self, duration: Duration) {
        self.record_phase(duration, |phases| {
            &mut phases.authorization_state_coordination
        });
    }

    pub fn mark_handler_entry(&self) {
        let mut lifecycle = self.lifecycle();
        if lifecycle.handler.active_entry.is_some() {
            return;
        }
        let at = Instant::now();
        if lifecycle.handler.entries > 0 {
            self.increment_reentry_count();
        }
        lifecycle.handler.entries = lifecycle.handler.entries.saturating_add(1);
        lifecycle.handler.first_entry.get_or_insert(at);
        lifecycle.handler.active_entry = Some(at);
        let event = self.lifecycle_event(ToolLifecycleBoundary::HandlerStart);
        if lifecycle.handler.entries < MAX_RETAINED_HANDLER_INVOCATIONS {
            lifecycle.events.push(event);
        } else {
            let index = lifecycle.events.len();
            if let Some(previous) = lifecycle.handler_tail.replace(HandlerLifecycleTail {
                entry: (index, event),
                exit: None,
            }) {
                lifecycle.handler_lifecycle_events_omitted_count = lifecycle
                    .handler_lifecycle_events_omitted_count
                    .saturating_add(1 + u32::from(previous.exit.is_some()));
            }
        }
    }

    pub fn mark_handler_exit(&self) {
        let mut lifecycle = self.lifecycle();
        let Some(entry) = lifecycle.handler.active_entry.take() else {
            return;
        };
        let at = Instant::now();
        lifecycle.handler.completed_duration = lifecycle
            .handler
            .completed_duration
            .saturating_add(at.saturating_duration_since(entry));
        lifecycle.handler.final_exit = Some(at);
        let event = self.lifecycle_event(ToolLifecycleBoundary::HandlerReturn);
        let index = lifecycle.events.len();
        if let Some(tail) = &mut lifecycle.handler_tail {
            tail.exit = Some((index, event));
        } else {
            lifecycle.events.push(event);
        }
    }

    pub fn mark_handler_exit_if_entered(&self) {
        self.mark_handler_exit();
    }

    fn record_phase(
        &self,
        duration: Duration,
        phase: impl FnOnce(&mut ToolPhaseTimings) -> &mut PhaseTiming,
    ) {
        let mut lifecycle = self.lifecycle();
        let handler_entries = lifecycle.handler.entries;
        phase(&mut lifecycle.phases).record(handler_entries, duration);
    }

    pub fn record_workspace_evidence_before(&self, duration: Duration) {
        self.record_phase(duration, |phases| &mut phases.workspace_evidence_before);
    }

    pub fn record_workspace_evidence_before_attribution(
        &self,
        cache_hit: bool,
        timed_out_git_dependencies: Vec<String>,
    ) {
        let _ = self.workspace_evidence_before_cache_hit.set(cache_hit);
        let _ = self
            .workspace_evidence_before_timed_out_git_dependencies
            .set(timed_out_git_dependencies);
    }

    pub fn record_workspace_evidence_after(&self, duration: Duration) {
        self.record_phase(duration, |phases| &mut phases.workspace_evidence_after);
    }

    pub fn record_pre_tool_hook(&self, duration: Duration) {
        self.record_phase(duration, |phases| &mut phases.pre_tool_hook);
    }

    pub fn record_post_tool_hook(&self, duration: Duration) {
        self.record_phase(duration, |phases| &mut phases.post_tool_hook);
    }

    pub fn record_output_projection(&self, duration: Duration) {
        self.record_phase(duration, |phases| &mut phases.output_projection);
    }

    pub fn record_history_persistence(&self, duration: Duration) {
        self.record_phase(duration, |phases| &mut phases.history_persistence);
    }

    pub fn mark_output_collected(&self) {
        self.output_collected_at.get_or_init(|| {
            // Use the same turn clock as HandlerStart and RelayDelivery. Adding
            // two truncated millisecond values can place collection before entry.
            (Instant::now(), self.turn_timing.monotonic_offset_ms())
        });
    }

    pub fn mark_exec_process_spawned(&self) {
        let mut lifecycle = self.lifecycle();
        if lifecycle.exec_process_spawned_at.is_none() {
            lifecycle.exec_process_spawned_at = Some(Instant::now());
            self.turn_timing.record_process_spawned();
            self.record_boundary_locked(&mut lifecycle, ToolLifecycleBoundary::ProcessSpawn, false);
        }
    }

    pub fn mark_exec_process_exited(&self) {
        let mut lifecycle = self.lifecycle();
        if lifecycle.exec_process_exited_at.is_none() {
            lifecycle.exec_process_exited_at = Some(Instant::now());
            if lifecycle.exec_process_spawned_at.is_some() {
                self.turn_timing.record_process_exited();
            }
            self.record_boundary_locked(&mut lifecycle, ToolLifecycleBoundary::ProcessExit, false);
        }
    }

    pub fn mark_relay_enqueue(&self) -> bool {
        let mut lifecycle = self.lifecycle();
        if lifecycle
            .events
            .iter()
            .any(|event| event.boundary == ToolLifecycleBoundary::RelayEnqueue)
        {
            return false;
        }
        self.turn_timing.adjust_relay_queue_depth(1);
        lifecycle.relay_queued = true;
        lifecycle
            .events
            .push(self.lifecycle_event(ToolLifecycleBoundary::RelayEnqueue));
        true
    }

    pub fn mark_relay_delivery(&self, execution_id: &ToolExecutionId) -> bool {
        if execution_id != &self.execution_id {
            return false;
        }
        let mut lifecycle = self.lifecycle();
        if !std::mem::take(&mut lifecycle.relay_queued) {
            return false;
        }
        // Delivery and abandonment both release the trace's own enqueue at most once.
        self.turn_timing.adjust_relay_queue_depth(-1);
        lifecycle.relay_delivered_at = Some(Instant::now());
        let at_ns = self.turn_timing.monotonic_offset_ns();
        lifecycle.relay_delivered_at_ns = at_ns;
        let at_ms = at_ns.map_or_else(
            || self.turn_timing.monotonic_offset_ms(),
            |ns| ns / 1_000_000,
        );
        lifecycle
            .events
            .push(self.lifecycle_event_at_ms(ToolLifecycleBoundary::RelayDelivery, at_ms));
        true
    }

    /// Release an enqueue whose result cannot be delivered without recording a delivery.
    pub fn abandon_relay(&self) {
        let mut lifecycle = self.lifecycle();
        if std::mem::take(&mut lifecycle.relay_queued) {
            self.turn_timing.adjust_relay_queue_depth(-1);
        }
    }

    pub fn record_outcome(&self, outcome: &'static str) {
        let mut lifecycle = self.lifecycle();
        lifecycle.outcome.get_or_insert(outcome);
        for (gate, end) in [
            ToolLifecycleBoundary::ResourceResolutionEnd,
            ToolLifecycleBoundary::DiffTrackerWaitEnd,
            ToolLifecycleBoundary::WorkspaceGateWaitEnd,
            ToolLifecycleBoundary::EvidenceTrackerWaitEnd,
        ]
        .into_iter()
        .enumerate()
        {
            if lifecycle.open_gate_boundaries[gate] {
                self.record_boundary_locked(&mut lifecycle, end, false);
            }
        }
    }

    pub fn record_exec_cleanup_state(
        &self,
        background_process_expected: bool,
        running_process_after_cleanup: bool,
    ) {
        self.exec_background_process_expected
            .store(background_process_expected, Ordering::Release);
        self.exec_running_process_after_cleanup
            .store(running_process_after_cleanup, Ordering::Release);
        self.exec_cleanup_state_recorded
            .store(true, Ordering::Release);
    }

    pub fn snapshot(&self, completed_at: Instant) -> ToolDispatchTimingSnapshot {
        self.snapshot_with_delivery_fallback(completed_at, None)
    }

    /// Nested results do not have their own model relay. Their existing local
    /// delivery metrics describe handoff to the parent tool at completion.
    pub fn snapshot_for_nested_result(&self, completed_at: Instant) -> ToolDispatchTimingSnapshot {
        self.snapshot_with_delivery_fallback(completed_at, Some(completed_at))
    }

    fn snapshot_with_delivery_fallback(
        &self,
        completed_at: Instant,
        delivery_fallback: Option<Instant>,
    ) -> ToolDispatchTimingSnapshot {
        let first_poll_at = self.first_poll_at.get().copied();
        let parallel_gate_admitted_at = self.parallel_gate_admitted_at.get().copied();
        // Process markers and their duration endpoints must describe the same
        // observation even when a background watcher races the relay snapshot.
        let (
            lifecycle_events,
            handler_lifecycle_events_omitted_count,
            relay_delivered_at_ns,
            outcome,
            handler,
            phases,
            exec_process_spawned_at,
            exec_process_exited_at,
            relay_delivered_at,
        ) = {
            let lifecycle = self.lifecycle();
            (
                lifecycle.snapshot_events(),
                lifecycle.handler_lifecycle_events_omitted_count,
                lifecycle.relay_delivered_at_ns,
                lifecycle.outcome,
                lifecycle.handler,
                lifecycle.phases,
                lifecycle.exec_process_spawned_at,
                lifecycle.exec_process_exited_at,
                lifecycle.relay_delivered_at,
            )
        };
        let (timer_waits, timer_waits_omitted_count) = {
            let history = self
                .timer_waits
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (history.waits.clone(), history.omitted_count)
        };
        let output_collected = self.output_collected_at.get().copied();
        let item_to_first_poll =
            first_poll_at.map(|at| at.saturating_duration_since(self.item_accepted_at));
        let parallel_gate_wait = first_poll_at
            .zip(parallel_gate_admitted_at)
            .map(|(polled, admitted)| admitted.saturating_duration_since(polled));
        let authorization_state_coordination = phases.authorization_state_coordination.duration;
        let first_poll_to_handler_entry = first_poll_at
            .zip(handler.first_entry)
            .map(|(polled, entered)| entered.saturating_duration_since(polled));
        let handler_duration = handler
            .final_exit
            .filter(|_| handler.active_entry.is_none())
            .map(|_| handler.completed_duration);
        let workspace_evidence_before = phases.workspace_evidence_before.duration;
        let workspace_evidence_after = phases.workspace_evidence_after.duration;
        let pre_tool_hook = phases.pre_tool_hook.duration;
        let post_tool_hook = phases.post_tool_hook.duration;
        let output_projection = phases.output_projection.duration;
        let history_persistence = phases.history_persistence.duration;
        let first_poll_to_output_collected = first_poll_at
            .zip(output_collected.map(|(at, _)| at))
            .map(|(polled, collected)| collected.saturating_duration_since(polled));
        let exec_request_to_spawn = exec_process_spawned_at
            .map(|spawned| spawned.saturating_duration_since(self.item_accepted_at));
        let exec_spawn_to_exit = exec_process_spawned_at
            .zip(exec_process_exited_at)
            .and_then(|(spawned, exited)| exited.checked_duration_since(spawned));
        let delivery_cutoff = relay_delivered_at.or(delivery_fallback);
        let exec_exit_to_delivery = delivery_cutoff.zip(exec_process_exited_at)
            .and_then(|(delivered, exited)| delivered.checked_duration_since(exited));
        let exec_spawn_to_delivery = delivery_cutoff.zip(exec_process_spawned_at)
            .and_then(|(delivered, spawned)| delivered.checked_duration_since(spawned));
        let post_handler = handler
            .final_exit
            .filter(|_| handler.active_entry.is_none())
            .map(|exited| completed_at.saturating_duration_since(exited));
        let total_duration = first_poll_at.map(|at| completed_at.saturating_duration_since(at));

        ToolDispatchTimingSnapshot {
            execution_id: self.execution_id.clone(),
            sampling_generation_id: self.sampling_generation_id.clone(),
            lifecycle_events,
            handler_lifecycle_events_omitted_count,
            relay_delivered_at_ns,
            timer_waits,
            timer_waits_omitted_count,
            duration_ns: TurnTimingToolDurationsNs {
                item_to_first_poll: item_to_first_poll.and_then(duration_ns),
                parallel_gate_wait: parallel_gate_wait.and_then(duration_ns),
                authorization_state_coordination: authorization_state_coordination
                    .and_then(duration_ns),
                first_poll_to_handler_entry: first_poll_to_handler_entry.and_then(duration_ns),
                handler_duration: handler_duration.and_then(duration_ns),
                workspace_evidence_before: workspace_evidence_before.and_then(duration_ns),
                workspace_evidence_after: workspace_evidence_after.and_then(duration_ns),
                pre_tool_hook: pre_tool_hook.and_then(duration_ns),
                post_tool_hook: post_tool_hook.and_then(duration_ns),
                output_projection: output_projection.and_then(duration_ns),
                history_persistence: history_persistence.and_then(duration_ns),
                first_poll_to_output_collected: first_poll_to_output_collected.and_then(duration_ns),
                exec_request_to_spawn: exec_request_to_spawn.and_then(duration_ns),
                exec_spawn_to_exit: exec_spawn_to_exit.and_then(duration_ns),
                exec_exit_to_delivery: exec_exit_to_delivery.and_then(duration_ns),
                exec_spawn_to_delivery: exec_spawn_to_delivery.and_then(duration_ns),
                post_handler: post_handler.and_then(duration_ns),
                total_duration: total_duration.and_then(duration_ns),
            },
            retry_count: self.retry_count.load(Ordering::Acquire),
            reentry_count: self.reentry_count.load(Ordering::Acquire),
            outcome,
            first_poll_at_ms: self.first_poll_at_ms.get().copied(),
            item_to_first_poll_ms: item_to_first_poll.and_then(duration_ms),
            parallel_gate_wait_ms: parallel_gate_wait.and_then(duration_ms),
            authorization_state_coordination_ms: authorization_state_coordination
                .and_then(duration_ms),
            first_poll_to_handler_entry_ms: first_poll_to_handler_entry.and_then(duration_ms),
            handler_duration_ms: handler_duration.and_then(duration_ms),
            workspace_evidence_before_ms: workspace_evidence_before.and_then(duration_ms),
            workspace_evidence_before_cache_hit: self
                .workspace_evidence_before_cache_hit
                .get()
                .copied(),
            workspace_evidence_before_timed_out_git_dependencies: self
                .workspace_evidence_before_timed_out_git_dependencies
                .get()
                .cloned()
                .unwrap_or_default(),
            workspace_evidence_after_ms: workspace_evidence_after.and_then(duration_ms),
            pre_tool_hook_ms: pre_tool_hook.and_then(duration_ms),
            post_tool_hook_ms: post_tool_hook.and_then(duration_ms),
            output_projection_ms: output_projection.and_then(duration_ms),
            history_persistence_ms: history_persistence.and_then(duration_ms),
            output_collected_at_ms: output_collected.map(|(_, at_ms)| at_ms),
            first_poll_to_output_collected_ms: first_poll_to_output_collected.and_then(duration_ms),
            exec_request_to_spawn_ms: exec_request_to_spawn.and_then(duration_ms),
            exec_spawn_to_exit_ms: exec_spawn_to_exit.and_then(duration_ms),
            exec_exit_to_delivery_ms: exec_exit_to_delivery.and_then(duration_ms),
            exec_spawn_to_delivery_ms: exec_spawn_to_delivery.and_then(duration_ms),
            exec_process_alive_at_delivery: exec_spawn_to_delivery.is_some()
                && exec_exit_to_delivery.is_none(),
            exec_cleanup_state_observed: self.exec_cleanup_state_recorded.load(Ordering::Acquire),
            exec_background_process_expected: self
                .exec_cleanup_state_recorded
                .load(Ordering::Acquire)
                && self
                    .exec_background_process_expected
                    .load(Ordering::Acquire),
            exec_running_process_after_cleanup: self
                .exec_cleanup_state_recorded
                .load(Ordering::Acquire)
                && self
                    .exec_running_process_after_cleanup
                    .load(Ordering::Acquire),
            post_handler_ms: post_handler.and_then(duration_ms),
            total_duration_ms: total_duration.and_then(duration_ms),
            parallel_gate_admitted: parallel_gate_admitted_at.is_some(),
            eager: self.eager,
        }
    }
}

fn duration_ms(duration: Duration) -> Option<u64> {
    u64::try_from(duration.as_millis()).ok()
}

fn duration_ns(duration: Duration) -> Option<u64> {
    u64::try_from(duration.as_nanos()).ok()
}

fn live_gate_boundary(boundary: ToolLifecycleBoundary) -> Option<(usize, bool)> {
    use ToolLifecycleBoundary::*;
    Some(match boundary {
        ResourceResolutionStart => (0, true),
        ResourceResolutionEnd => (0, false),
        DiffTrackerWaitStart => (1, true),
        DiffTrackerWaitEnd => (1, false),
        WorkspaceGateWaitStart => (2, true),
        WorkspaceGateWaitEnd => (2, false),
        EvidenceTrackerWaitStart => (3, true),
        EvidenceTrackerWaitEnd => (3, false),
        _ => return None,
    })
}

impl Drop for ToolDispatchTiming {
    fn drop(&mut self) {
        let lifecycle = self
            .lifecycle
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Cancelled admission may have no End, and an abandoned result may
        // have no Delivery. Unwind only shared increments this trace owns.
        for (gate, owned) in lifecycle.owned_live_gates.into_iter().enumerate() {
            if owned {
                self.turn_timing.adjust_live_gate(gate, false);
            }
        }
        if lifecycle.relay_queued {
            self.turn_timing.adjust_relay_queue_depth(-1);
        }
    }
}

pub async fn scope_tool_dispatch_timing<F>(
    timing: Arc<ToolDispatchTiming>,
    future: F,
) -> F::Output
where
    F: Future,
{
    let observation = codex_utils_pty::process_observation::ProcessObservationContext::new(
        Arc::clone(&timing.process_observations),
        timing.execution_id.0.clone(),
    );
    observation
        .scope(ACTIVE_TOOL_DISPATCH_TIMING.scope(timing, future))
        .await
}

pub fn record_authorization_state_coordination(duration: Duration) {
    let _ = ACTIVE_TOOL_DISPATCH_TIMING.try_with(|timing| {
        timing.record_authorization_state_coordination(duration);
    });
}

pub fn mark_tool_handler_entry() {
    let _ = ACTIVE_TOOL_DISPATCH_TIMING.try_with(|timing| timing.mark_handler_entry());
}

pub fn mark_tool_handler_exit() {
    let _ = ACTIVE_TOOL_DISPATCH_TIMING.try_with(|timing| timing.mark_handler_exit());
}

pub fn mark_exec_process_spawned() {
    let _ = ACTIVE_TOOL_DISPATCH_TIMING.try_with(|timing| timing.mark_exec_process_spawned());
}

pub fn mark_exec_process_exited() {
    let _ = ACTIVE_TOOL_DISPATCH_TIMING.try_with(|timing| timing.mark_exec_process_exited());
}

pub fn record_exec_cleanup_state(
    background_process_expected: bool,
    running_process_after_cleanup: bool,
) {
    let _ = ACTIVE_TOOL_DISPATCH_TIMING.try_with(|timing| {
        timing
            .record_exec_cleanup_state(background_process_expected, running_process_after_cleanup);
    });
}

pub fn active_tool_dispatch_timing() -> Option<Arc<ToolDispatchTiming>> {
    ACTIVE_TOOL_DISPATCH_TIMING.try_with(Arc::clone).ok()
}

/// Instrument the existing await without changing admission or lock ordering.
pub async fn observe_resource_wait<F: Future>(resource: &str, future: F) -> F::Output {
    if let Some(timing) = ACTIVE_TOOL_BLOCKING_TIMING.try_with(Arc::clone).ok()
        .or_else(active_tool_dispatch_timing)
        && let Some(turn) = timing.turn_timing_state()
    {
        turn.observe_wait(
            &timing.execution_id().0,
            resource,
            codex_protocol::timing::TurnTimingBlockingCategory::ResourceContention,
            future,
        ).await
    } else {
        future.await
    }
}

/// Admission runs before handler/process observation. Scope only blocking
/// attribution here so baseline/Git processes do not become tool execution.
pub async fn scope_tool_blocking_timing<F: Future>(
    timing: Arc<ToolDispatchTiming>, future: F,
) -> F::Output {
    ACTIVE_TOOL_BLOCKING_TIMING.scope(timing, future).await
}

/// Separates startup stages in structured logs without changing the rollout wire
/// schema. RAII includes failed and cancelled attempts, not just successful spawns.
pub struct ToolPhaseGuard {
    phase: &'static str,
    started_at: Instant,
    timing: Option<Arc<ToolDispatchTiming>>,
}

pub fn begin_tool_phase(phase: &'static str) -> ToolPhaseGuard {
    ToolPhaseGuard {
        phase,
        started_at: Instant::now(),
        timing: active_tool_dispatch_timing(),
    }
}

impl Drop for ToolPhaseGuard {
    fn drop(&mut self) {
        tracing::info!(
            target: "codex_core::tools::execution_phase",
            phase = self.phase,
            elapsed_ms = self.started_at.elapsed().as_secs_f64() * 1_000.0,
            execution_id = self.timing.as_ref().map(|timing| timing.execution_id().0.as_str()),
            "tool execution phase completed"
        );
    }
}

macro_rules! record_phase {
    ($name:ident, $method:ident) => {
        pub fn $name(duration: Duration) {
            let _ = ACTIVE_TOOL_DISPATCH_TIMING.try_with(|timing| timing.$method(duration));
        }
    };
}

record_phase!(record_pre_tool_hook, record_pre_tool_hook);
record_phase!(record_post_tool_hook, record_post_tool_hook);
record_phase!(record_output_projection, record_output_projection);
record_phase!(record_history_persistence, record_history_persistence);
