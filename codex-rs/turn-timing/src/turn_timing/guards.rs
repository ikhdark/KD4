use std::sync::Arc;

use codex_api::ResponseEvent;

use super::legacy::LegacyPhase;
use super::ClientCriticalPhaseTiming;
use super::MAX_MODEL_REQUEST_TIMINGS;
use super::TurnTimingState;
use super::TurnTimingStateInner;
use super::add_saturating;

impl Drop for TurnPreparationPhaseGuard<'_> {
    fn drop(&mut self) {
        let Some(mut phase_guard) = self.phase_guard.take() else {
            return;
        };
        if self.resume_preparation && phase_guard.active {
            phase_guard.active = false;
            let active = self
                .timing
                .transition_local_phase(self.phase, TurnLocalPhase::Preparation);
            *self.preparation = Some(TurnTimingGuard {
                timing: Arc::clone(&self.timing),
                kind: GuardKind::Local(TurnLocalPhase::Preparation),
                active,
            });
        }
    }
}

impl Drop for TurnTimingGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut state = self.timing.state();
        let sample = self.timing.clock.sample();
        state.end_guard(sample.time.monotonic_ns, self.kind);
    }
}

fn decrement(counter: &mut u32) -> bool {
    if *counter == 0 {
        return false;
    }
    *counter -= 1;
    true
}

impl TurnTimingState {
    pub fn begin_sampling(self: &Arc<Self>) -> TurnTimingGuard {
        self.begin_guard(GuardKind::LegacySampling)
    }

    pub fn begin_tool_blocking(self: &Arc<Self>) -> TurnTimingGuard {
        self.begin_guard(GuardKind::LegacyToolBlocking)
    }

    pub fn begin_model_stream_wait(self: &Arc<Self>) -> TurnTimingGuard {
        self.begin_guard(GuardKind::ModelStreamWait)
    }

    pub fn begin_model_stream_processing(
        self: &Arc<Self>,
        event: &ResponseEvent,
    ) -> Option<TurnTimingGuard> {
        // Once Completed arrives, token accounting, history updates, and output
        // flushing are client bookkeeping, not work overlapping the provider.
        // Keep concurrent tools in their own bucket rather than finalizing.
        (!matches!(event, ResponseEvent::Completed { .. }))
            .then(|| self.begin_guard(GuardKind::ModelStreamProcessing))
    }

    /// Process observation is independent of runtime guards and never extends
    /// the canonical tool bucket through a yield or a later turn.
    pub fn record_process_spawned(&self) {
        let mut state = self.state();
        if state.started_sample.is_none() || state.completed_snapshot.is_some() {
            return;
        }
        state.advance(self.clock.sample().time.monotonic_ns);
        state.activity.observed_processes = state.activity.observed_processes.saturating_add(1);
    }

    pub fn record_process_exited(&self) {
        let mut state = self.state();
        if state.started_sample.is_none() || state.completed_snapshot.is_some() {
            return;
        }
        state.advance(self.clock.sample().time.monotonic_ns);
        state.activity.observed_processes = state.activity.observed_processes.saturating_sub(1);
    }

    pub fn begin_tool_execution(self: &Arc<Self>) -> TurnTimingGuard {
        let origin = crate::tool_dispatch_trace::active_tool_dispatch_timing()
            .map(|timing| timing.sampling_generation_index())
            .unwrap_or_else(|| self.state().current_generation_index);
        self.begin_guard(GuardKind::ToolExecution(origin))
    }

    pub fn begin_interactive_wait(
        self: &Arc<Self>,
        kind: InteractiveWaitKind,
    ) -> TurnTimingGuard {
        self.begin_guard(GuardKind::InteractiveWait(kind))
    }

    pub fn begin_retry_backoff(self: &Arc<Self>) -> TurnTimingGuard {
        self.begin_guard(GuardKind::RetryBackoff)
    }

    pub fn begin_standalone_work(self: &Arc<Self>) -> TurnTimingGuard {
        self.begin_guard(GuardKind::StandaloneWork)
    }

    pub fn begin_local_phase(self: &Arc<Self>, phase: TurnLocalPhase) -> TurnTimingGuard {
        self.begin_guard(GuardKind::Local(phase))
    }

    pub fn begin_request_preparation(
        self: &Arc<Self>,
        preparation: &mut Option<TurnTimingGuard>,
    ) {
        debug_assert!(
            preparation.is_none(),
            "request preparation must be consumed before the next generation"
        );
        if preparation.is_none() {
            {
                let mut state = self.state();
                state.advance(self.clock.sample().time.monotonic_ns);
                state.pending_request_setup = Some(ClientCriticalPhaseTiming::default());
                if state.dispatch_ready_snapshot.is_none()
                    && let Some(now) = state.last_monotonic_ns
                    && let Some(elapsed) = state.elapsed_since_start(now)
                {
                    state
                        .milestones
                        .first_request_preparation_started_ns
                        .get_or_insert(elapsed);
                }
            }
            *preparation = Some(self.begin_local_phase(TurnLocalPhase::Preparation));
        }
    }

    pub fn finish_request_preparation(&self, preparation: &mut Option<TurnTimingGuard>) {
        drop(preparation.take());
        // Dispatch consumes this snapshot; a pre-dispatch failure must discard
        // it rather than leak its setup time into a later generation.
        self.state().pending_request_setup = None;
    }

    pub fn begin_startup_prewarm_wait_outside_preparation<'a>(
        self: &Arc<Self>,
        preparation: &'a mut Option<TurnTimingGuard>,
    ) -> TurnPreparationPhaseGuard<'a> {
        self.begin_phase_outside_preparation(preparation, TurnLocalPhase::StartupPrewarmWait)
    }

    fn begin_phase_outside_preparation<'a>(
        self: &Arc<Self>,
        preparation: &'a mut Option<TurnTimingGuard>,
        phase: TurnLocalPhase,
    ) -> TurnPreparationPhaseGuard<'a> {
        debug_assert_ne!(phase, TurnLocalPhase::Preparation);
        let mut prior_preparation = preparation.take();
        let resume_preparation = prior_preparation.as_ref().is_some_and(|guard| guard.active);
        let phase_guard = if resume_preparation {
            let Some(prior_preparation) = prior_preparation.as_mut() else {
                unreachable!("active preparation guard must be present");
            };
            debug_assert!(Arc::ptr_eq(&prior_preparation.timing, self));
            debug_assert_eq!(
                prior_preparation.kind,
                GuardKind::Local(TurnLocalPhase::Preparation)
            );
            prior_preparation.active = false;
            TurnTimingGuard {
                timing: Arc::clone(self),
                kind: GuardKind::Local(phase),
                active: self.transition_local_phase(TurnLocalPhase::Preparation, phase),
            }
        } else {
            self.begin_local_phase(phase)
        };
        drop(prior_preparation);
        TurnPreparationPhaseGuard {
            timing: Arc::clone(self),
            preparation,
            phase,
            phase_guard: Some(phase_guard),
            resume_preparation,
        }
    }

    fn transition_local_phase(&self, from: TurnLocalPhase, to: TurnLocalPhase) -> bool {
        let mut state = self.state();
        let sample = self.clock.sample();
        state.transition_local_phase(sample.time.monotonic_ns, from, to)
    }

    pub fn begin_finalization(&self) {
        let mut state = self.state();
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        if state.completed_snapshot.is_some() || state.activity.finalizing {
            state.invalid_transition();
            return;
        }
        state.activity.finalizing = true;
        state.validate_activity();
    }

    /// Fail-safe completion can inherit an active phase or an already
    /// completed snapshot. Neither is a second finalization transition.
    pub fn resume_finalization(&self) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() || state.activity.finalizing {
            return;
        }
        let sample = self.clock.sample();
        state.advance(sample.time.monotonic_ns);
        state.activity.finalizing = true;
        state.validate_activity();
    }

    pub(super) fn begin_guard(self: &Arc<Self>, kind: GuardKind) -> TurnTimingGuard {
        let mut state = self.state();
        let sample = self.clock.sample();
        let active = state.begin_guard(sample.time.monotonic_ns, kind);
        TurnTimingGuard {
            timing: Arc::clone(self),
            kind,
            active,
        }
    }
}

impl TurnTimingStateInner {
    fn begin_guard(&mut self, now_ns: u128, kind: GuardKind) -> bool {
        self.advance(now_ns);
        if self.started_sample.is_none() || self.completed_snapshot.is_some() {
            self.invalid_transition();
            return false;
        }
        match kind {
            GuardKind::LegacySampling => {
                if !self.legacy.begin(now_ns, LegacyPhase::Sampling) {
                    if self.legacy.active_phase == Some(LegacyPhase::Sampling) {
                        self.invalid_transition();
                    }
                    return false;
                }
            }
            GuardKind::LegacyToolBlocking => {
                if !self.legacy.begin(now_ns, LegacyPhase::ToolBlocking) {
                    if self.legacy.active_phase == Some(LegacyPhase::ToolBlocking) {
                        self.invalid_transition();
                    }
                    return false;
                }
            }
            GuardKind::ModelRequestWait => {
                self.activity.model = self.activity.model.saturating_add(1);
                self.activity.model_request_wait =
                    self.activity.model_request_wait.saturating_add(1);
            }
            GuardKind::ModelStreamWait => {
                self.activity.model = self.activity.model.saturating_add(1);
                self.activity.model_stream_wait = self.activity.model_stream_wait.saturating_add(1);
            }
            GuardKind::ModelStreamProcessing => {
                self.activity.model = self.activity.model.saturating_add(1);
                self.activity.model_stream_processing =
                    self.activity.model_stream_processing.saturating_add(1);
            }
            GuardKind::ToolExecution(origin) => {
                self.activity.tool = self.activity.tool.saturating_add(1);
                if let Some(origin) = origin {
                    if self.active_tool_origins.contains_key(&origin)
                        || self.active_tool_origins.len() < MAX_MODEL_REQUEST_TIMINGS
                    {
                        let count = self.active_tool_origins.entry(origin).or_default();
                        count.0 = count.0.saturating_add(1);
                    } else {
                        self.model_request_history_truncated = true;
                    }
                }
            }
            GuardKind::InteractiveWait(kind) => {
                self.activity.interactive = self.activity.interactive.saturating_add(1);
                self.increment_wait_count(kind);
            }
            GuardKind::RetryBackoff => {
                if self.activity.retry == 0 {
                    self.retry_decisions.begin_wait(now_ns);
                }
                self.activity.retry = self.activity.retry.saturating_add(1);
            }
            GuardKind::StandaloneWork => {
                self.activity.standalone = self.activity.standalone.saturating_add(1);
            }
            GuardKind::Local(phase) => self.increment_local_activity(phase),
        }
        self.validate_activity();
        true
    }

    fn end_guard(&mut self, now_ns: u128, kind: GuardKind) {
        if self.completed_snapshot.is_some() {
            return;
        }
        self.advance(now_ns);
        let valid = match kind {
            GuardKind::LegacySampling => self.legacy.end(now_ns, LegacyPhase::Sampling),
            GuardKind::LegacyToolBlocking => self.legacy.end(now_ns, LegacyPhase::ToolBlocking),
            GuardKind::ModelRequestWait => {
                self.pending_request_setup = None;
                // The dispatched attempt still owns stream delivery. Only a terminal
                // observation, attempt end or new request clears its dispatch state.
                decrement(&mut self.activity.model_request_wait)
                    && decrement(&mut self.activity.model)
            }
            GuardKind::ModelStreamWait => {
                decrement(&mut self.activity.model_stream_wait)
                    && decrement(&mut self.activity.model)
            }
            GuardKind::ModelStreamProcessing => {
                decrement(&mut self.activity.model_stream_processing)
                    && decrement(&mut self.activity.model)
            }
            GuardKind::ToolExecution(origin) => {
                if let Some(origin) = origin
                    && let std::collections::btree_map::Entry::Occupied(mut count) =
                        self.active_tool_origins.entry(origin)
                {
                    let remaining = count.get().0.saturating_sub(1);
                    count.get_mut().0 = remaining;
                    if remaining == 0 {
                        let (_, elapsed_ns) = count.remove();
                        if let Some(request) = self.model_requests.iter_mut().find(|request| request.owns_generation(origin)) {
                            add_saturating(
                                &mut request.tool_active_union_ns,
                                elapsed_ns,
                                &mut self.counters.saturation_count,
                            );
                        }
                    }
                }
                decrement(&mut self.activity.tool)
            }
            GuardKind::InteractiveWait(_) => decrement(&mut self.activity.interactive),
            GuardKind::RetryBackoff => {
                let valid = decrement(&mut self.activity.retry);
                if self.activity.retry == 0 {
                    self.retry_decisions.end_wait(now_ns);
                }
                valid
            }
            GuardKind::StandaloneWork => decrement(&mut self.activity.standalone),
            GuardKind::Local(phase) => self.decrement_local_activity(phase),
        };
        if !valid {
            self.invalid_transition();
        }
        self.validate_activity();
    }

    fn transition_local_phase(
        &mut self,
        now_ns: u128,
        from: TurnLocalPhase,
        to: TurnLocalPhase,
    ) -> bool {
        if self.completed_snapshot.is_some() {
            return false;
        }
        self.advance(now_ns);
        if self.started_sample.is_none() {
            self.invalid_transition();
            return false;
        }
        if !self.decrement_local_activity(from) {
            self.invalid_transition();
            return false;
        }
        self.increment_local_activity(to);
        self.validate_activity();
        true
    }

    fn increment_wait_count(&mut self, kind: InteractiveWaitKind) {
        let counter = match kind {
            InteractiveWaitKind::Approval => &mut self.counters.approval_wait_count,
            InteractiveWaitKind::Permission => &mut self.counters.permission_wait_count,
            InteractiveWaitKind::UserInput => &mut self.counters.user_input_wait_count,
            InteractiveWaitKind::McpElicitation => &mut self.counters.mcp_elicitation_wait_count,
        };
        *counter = counter.saturating_add(1);
    }

    fn local_activity_counter(&mut self, phase: TurnLocalPhase) -> &mut u32 {
        match phase {
            TurnLocalPhase::Preparation => &mut self.activity.preparation,
            TurnLocalPhase::Planning => &mut self.activity.planning,
            TurnLocalPhase::HistorySnapshot => &mut self.activity.history_snapshot,
            TurnLocalPhase::Normalization => &mut self.activity.normalization,
            TurnLocalPhase::PromptConstruction => &mut self.activity.prompt_construction,
            TurnLocalPhase::RequestTransformation => &mut self.activity.request_transformation,
            TurnLocalPhase::Compaction => &mut self.activity.compaction,
            TurnLocalPhase::Persistence => &mut self.activity.persistence,
            TurnLocalPhase::Serialization => &mut self.activity.serialization,
            TurnLocalPhase::RouterBuild => &mut self.activity.router_build,
            TurnLocalPhase::StartupPrewarmWait => &mut self.activity.startup_prewarm_wait,
            TurnLocalPhase::ExecutorReadinessWait => &mut self.activity.executor_readiness_wait,
            TurnLocalPhase::TransportReadiness => &mut self.activity.transport_readiness,
        }
    }

    fn increment_local_activity(&mut self, phase: TurnLocalPhase) {
        let counter = self.local_activity_counter(phase);
        *counter = counter.saturating_add(1);
    }

    fn decrement_local_activity(&mut self, phase: TurnLocalPhase) -> bool {
        decrement(self.local_activity_counter(phase))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GuardKind {
    LegacySampling,
    LegacyToolBlocking,
    ModelRequestWait,
    ModelStreamWait,
    ModelStreamProcessing,
    ToolExecution(Option<u32>),
    InteractiveWait(InteractiveWaitKind),
    RetryBackoff,
    StandaloneWork,
    Local(TurnLocalPhase),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InteractiveWaitKind {
    Approval,
    Permission,
    UserInput,
    McpElicitation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnLocalPhase {
    Preparation,
    Planning,
    HistorySnapshot,
    Normalization,
    PromptConstruction,
    RequestTransformation,
    Compaction,
    Persistence,
    Serialization,
    RouterBuild,
    StartupPrewarmWait,
    ExecutorReadinessWait,
    TransportReadiness,
}

#[must_use]
pub struct TurnTimingGuard {
    timing: Arc<TurnTimingState>,
    kind: GuardKind,
    active: bool,
}

/// Temporarily attributes a non-preparation phase outside the request-preparation lane.
/// Dropping the guard restores preparation only when it was active before the operation.
#[must_use]
pub struct TurnPreparationPhaseGuard<'a> {
    timing: Arc<TurnTimingState>,
    preparation: &'a mut Option<TurnTimingGuard>,
    phase: TurnLocalPhase,
    phase_guard: Option<TurnTimingGuard>,
    resume_preparation: bool,
}
