use super::{ActiveSet, ExclusiveTiming, TurnTimingStateInner, add_saturating};

impl ExclusiveTiming {
    pub(super) fn total_ns(&self) -> u128 {
        self.model_only_ns
            .saturating_add(self.tool_only_ns)
            .saturating_add(self.model_tool_overlap_ns)
            .saturating_add(self.interactive_only_wait_ns)
            .saturating_add(self.interactive_machine_overlap_ns)
            .saturating_add(self.retry_only_ns)
            .saturating_add(self.orchestration_ns)
            .saturating_add(self.standalone_work_ns)
            .saturating_add(self.finalization_ns)
            .saturating_add(self.unclassified_ns)
    }

    fn add(&mut self, phase: ExclusivePhase, elapsed_ns: u128) -> bool {
        let target = match phase {
            ExclusivePhase::ModelOnly => &mut self.model_only_ns,
            ExclusivePhase::ToolOnly => &mut self.tool_only_ns,
            ExclusivePhase::ModelToolOverlap => &mut self.model_tool_overlap_ns,
            ExclusivePhase::InteractiveOnly => &mut self.interactive_only_wait_ns,
            ExclusivePhase::InteractiveMachineOverlap => &mut self.interactive_machine_overlap_ns,
            ExclusivePhase::RetryOnly => &mut self.retry_only_ns,
            ExclusivePhase::Orchestration => &mut self.orchestration_ns,
            ExclusivePhase::StandaloneWork => &mut self.standalone_work_ns,
            ExclusivePhase::Finalization => &mut self.finalization_ns,
            ExclusivePhase::Unclassified => &mut self.unclassified_ns,
        };
        let saturated = target.checked_add(elapsed_ns).is_none();
        *target = target.saturating_add(elapsed_ns);
        saturated
    }
}

impl ActiveSet {
    fn has_explicit_machine_activity(self) -> bool {
        self.model > 0 || self.tool > 0 || self.retry > 0 || self.standalone > 0
    }

    /// A request wait opens before the client prepares its physical attempt.
    /// Transport readiness closes at dispatch-ready, so a request wait it
    /// overlaps is client-side setup the provider has not received yet.
    fn provider_request_wait(self) -> bool {
        self.model_request_wait > 0
            && self.provider_request_dispatched
            && self.transport_readiness == 0
    }

    /// Model time the provider can be serving. Validation still counts
    /// pre-dispatch request setup as explicit machine activity.
    fn provider_model_active(self) -> bool {
        self.provider_request_dispatched
            && (self.provider_request_wait()
                || self.model_stream_wait > 0
                || self.model_stream_processing > 0)
    }

    fn is_supported(self) -> bool {
        if self.finalizing {
            return !self.has_explicit_machine_activity() && self.interactive == 0;
        }
        if self.standalone > 0 {
            return self.model == 0 && self.tool == 0 && self.retry == 0;
        }
        if self.retry > 0 {
            // A lower HTTP retry retains the outer request-wait envelope.
            // It is not provider/model work once that transport attempt ended.
            return self.model == self.model_request_wait
                && !self.provider_model_active() && self.tool == 0;
        }
        true
    }

    fn is_contradictory(self) -> bool {
        self.finalizing && (self.has_explicit_machine_activity() || self.interactive > 0)
    }

    fn exclusive_phase(self) -> ExclusivePhase {
        if !self.is_supported() {
            return ExclusivePhase::Unclassified;
        }
        if self.interactive > 0 {
            return if self.has_explicit_machine_activity() {
                ExclusivePhase::InteractiveMachineOverlap
            } else {
                ExclusivePhase::InteractiveOnly
            };
        }
        if self.finalizing {
            return ExclusivePhase::Finalization;
        }
        let model = self.provider_model_active();
        if model && self.tool > 0 {
            return ExclusivePhase::ModelToolOverlap;
        }
        if model {
            return ExclusivePhase::ModelOnly;
        }
        if self.tool > 0 {
            return ExclusivePhase::ToolOnly;
        }
        if self.retry > 0 {
            return ExclusivePhase::RetryOnly;
        }
        if self.standalone > 0 {
            return ExclusivePhase::StandaloneWork;
        }
        ExclusivePhase::Orchestration
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ExclusivePhase {
    ModelOnly,
    ToolOnly,
    ModelToolOverlap,
    InteractiveOnly,
    InteractiveMachineOverlap,
    RetryOnly,
    Orchestration,
    StandaloneWork,
    Finalization,
    Unclassified,
}

impl ExclusivePhase {
    pub(super) fn wire_name(self) -> &'static str {
        match self {
            Self::ModelOnly => "modelOnly",
            Self::ToolOnly => "toolOnly",
            Self::ModelToolOverlap => "modelPlusTool",
            Self::InteractiveOnly => "interactiveOnlyWait",
            Self::InteractiveMachineOverlap => "interactivePlusMachine",
            Self::RetryOnly => "retryOnly",
            Self::Orchestration => "orchestration",
            Self::StandaloneWork => "standaloneWork",
            Self::Finalization => "finalization",
            Self::Unclassified => "unclassified",
        }
    }
}

impl TurnTimingStateInner {
    pub(super) fn advance(&mut self, observed_now_ns: u128) {
        if self.completed_snapshot.is_some() {
            return;
        }
        let Some(previous_ns) = self.last_monotonic_ns else {
            return;
        };
        let now_ns = if observed_now_ns < previous_ns {
            self.counters.clock_regression_count =
                self.counters.clock_regression_count.saturating_add(1);
            previous_ns
        } else {
            observed_now_ns
        };
        let elapsed_ns = now_ns.saturating_sub(previous_ns);
        self.last_monotonic_ns = Some(now_ns);
        if elapsed_ns > 0
            && let Some(started) = self.started_sample
        {
            let start_ns = u64::try_from(previous_ns.saturating_sub(started.time.monotonic_ns))
                .unwrap_or(u64::MAX);
            let end_ns =
                u64::try_from(now_ns.saturating_sub(started.time.monotonic_ns)).unwrap_or(u64::MAX);
            let mut interval = codex_protocol::timing::TurnTimingActivityInterval {
                start_ns,
                end_ns,
                phase: self.activity.exclusive_phase().wire_name().to_string(),
                model_active: self.activity.provider_model_active(),
                tool_active: self.activity.tool > 0,
                process_in_flight: self.activity.observed_processes > 0,
                interactive_wait: self.activity.interactive > 0,
                compaction: self.activity.compaction > 0,
                planning: self.activity.planning > 0,
            };
            let intervals = &mut self.activity_timeline.intervals;
            let merged = intervals.last_mut().is_some_and(|last| {
                let saved_start = interval.start_ns;
                interval.start_ns = last.start_ns;
                let saved_end = interval.end_ns;
                interval.end_ns = last.end_ns;
                let same = last.end_ns == saved_start && *last == interval;
                interval.start_ns = saved_start;
                interval.end_ns = saved_end;
                if same {
                    last.end_ns = end_ns;
                }
                same
            });
            if !merged {
                if self.checkpoint_activity_prefix + intervals.len() < 8192 {
                    intervals.push(interval);
                } else {
                    self.activity_timeline.dropped_intervals =
                        self.activity_timeline.dropped_intervals.saturating_add(1);
                    self.activity_timeline.record_coarse_interval(&interval);
                }
            }
        }
        if self
            .exclusive
            .add(self.activity.exclusive_phase(), elapsed_ns)
        {
            self.saturated();
        }
        self.add_unions(elapsed_ns);
        self.add_local_unions(elapsed_ns);
        self.add_client_critical_phase_unions(elapsed_ns);
        if self.dispatch_ready_snapshot.is_none()
            // The named client-critical phases are the wire/request detail,
            // while local phases own the rest of pending-turn preparation.
            // Attribute their union here so nested work is counted once and
            // pre-dispatch orchestration does not fall into "unattributed".
            && (self.activity.preparation > 0
                || self.activity.planning > 0
                || self.activity.compaction > 0
                || self.activity.persistence > 0
                || self.activity.router_build > 0
                || self.activity.startup_prewarm_wait > 0
                || self.activity.executor_readiness_wait > 0
                || self.activity.history_snapshot > 0
                || self.activity.normalization > 0
                || self.activity.prompt_construction > 0
                || self.activity.request_transformation > 0
                || self.activity.serialization > 0
                || self.activity.transport_readiness > 0)
        {
            self.attributed_client_union_ns =
                self.attributed_client_union_ns.saturating_add(elapsed_ns);
        }
        self.legacy.advance(now_ns);
    }

    fn add_unions(&mut self, elapsed_ns: u128) {
        if self.activity.provider_model_active() {
            add_saturating(
                &mut self.unions.model_active_ns,
                elapsed_ns,
                &mut self.counters.saturation_count,
            );
        }
        if self.activity.provider_request_wait() {
            add_saturating(
                &mut self.unions.model_request_wait_ns,
                elapsed_ns,
                &mut self.counters.saturation_count,
            );
        }
        if self.activity.model_stream_wait > 0 {
            add_saturating(
                &mut self.unions.model_stream_wait_ns,
                elapsed_ns,
                &mut self.counters.saturation_count,
            );
            if let Some(request) = self.model_requests.last_mut() {
                add_saturating(
                    &mut request.model_stream_wait_ns,
                    elapsed_ns,
                    &mut self.counters.saturation_count,
                );
            }
        }
        if self.activity.model_stream_processing > 0 {
            add_saturating(
                &mut self.unions.model_stream_processing_ns,
                elapsed_ns,
                &mut self.counters.saturation_count,
            );
        }
        if self.activity.tool > 0 {
            add_saturating(
                &mut self.unions.tool_active_ns,
                elapsed_ns,
                &mut self.counters.saturation_count,
            );
            for (_, origin_elapsed_ns) in self.active_tool_origins.values_mut() {
                add_saturating(
                    origin_elapsed_ns,
                    elapsed_ns,
                    &mut self.counters.saturation_count,
                );
            }
        }
        if self.activity.interactive > 0 {
            add_saturating(
                &mut self.unions.interactive_wait_ns,
                elapsed_ns,
                &mut self.counters.saturation_count,
            );
        }
    }

    fn add_local_unions(&mut self, elapsed_ns: u128) {
        let active = self.activity;
        let saturation_count = &mut self.counters.saturation_count;
        for (is_active, target) in [
            (active.preparation > 0, &mut self.local.preparation_ns),
            (active.planning > 0, &mut self.local.planning_ns),
            (active.compaction > 0, &mut self.local.compaction_ns),
            (active.persistence > 0, &mut self.local.persistence_ns),
            (active.serialization > 0, &mut self.local.serialization_ns),
            (active.router_build > 0, &mut self.local.router_build_ns),
            (
                active.startup_prewarm_wait > 0,
                &mut self.local.startup_prewarm_wait_ns,
            ),
            (
                active.executor_readiness_wait > 0,
                &mut self.local.executor_readiness_wait_ns,
            ),
        ] {
            if is_active {
                add_saturating(target, elapsed_ns, saturation_count);
            }
        }
        if active.planning > 0 && active.compaction > 0 {
            add_saturating(
                &mut self.local.planning_compaction_overlap_ns,
                elapsed_ns,
                saturation_count,
            );
        }
    }

    fn add_client_critical_phase_unions(&mut self, elapsed_ns: u128) {
        let active = self.activity;
        let saturation_count = &mut self.counters.saturation_count;
        for phases in [
            self.dispatch_ready_snapshot
                .is_none()
                .then_some(&mut self.client_critical_phases),
            self.pending_request_setup.as_mut(),
        ]
        .into_iter()
        .flatten()
        {
            for (is_active, target) in [
                (active.preparation > 0, &mut phases.preparation_ns),
                (active.router_build > 0, &mut phases.router_build_ns),
                (
                    active.executor_readiness_wait > 0,
                    &mut phases.executor_readiness_wait_ns,
                ),
                (
                    active.startup_prewarm_wait > 0,
                    &mut phases.startup_prewarm_wait_ns,
                ),
                (active.persistence > 0, &mut phases.persistence_ns),
                (active.history_snapshot > 0, &mut phases.history_snapshot_ns),
                (active.normalization > 0, &mut phases.normalization_ns),
                (
                    active.prompt_construction > 0,
                    &mut phases.prompt_construction_ns,
                ),
                (
                    active.request_transformation > 0,
                    &mut phases.request_transformation_ns,
                ),
                (active.serialization > 0, &mut phases.serialization_ns),
                (
                    active.transport_readiness > 0,
                    &mut phases.transport_readiness_ns,
                ),
            ] {
                if is_active {
                    add_saturating(target, elapsed_ns, saturation_count);
                }
            }
        }
    }

    pub(super) fn validate_activity(&mut self) {
        if self.activity.is_contradictory() {
            self.invalid_transition();
        }
    }
}
