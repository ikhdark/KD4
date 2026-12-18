use super::*;

const TASK_DURATION_METRIC: &str = "codex.multi_agent.task.duration_ms";

const TASK_COORDINATOR_ZERO_ACTIVE_DURATION_METRIC: &str =
    "codex.multi_agent.task.coordinator_zero_active.duration_ms";
const TASK_COORDINATOR_ZERO_ACTIVE_RATIO_METRIC: &str =
    "codex.multi_agent.task.coordinator_zero_active.basis_points";
const TASK_TOKEN_USAGE_METRIC: &str = "codex.multi_agent.task.token_usage";
const TOKEN_CLASS_TAG: &str = "token_class";
const TASK_INFERENCE_CALLS_METRIC: &str = "codex.multi_agent.task.inference_calls";
const TASK_CONCURRENCY_UTILIZATION_METRIC: &str =
    "codex.multi_agent.task.concurrency_utilization.basis_points";
const TASK_ACCEPTANCE_CLOSURE_METRIC: &str =
    "codex.multi_agent.task.acceptance_closure.basis_points";
const TASK_READ_SCOPE_OVERLAP_METRIC: &str = "codex.multi_agent.task.read_scope_overlap";
const TASK_CONFLICT_METRIC: &str = "codex.multi_agent.task.conflict";
const TASK_DRIFT_METRIC: &str = "codex.multi_agent.task.drift";
const TASK_REVIEW_GATE_METRIC: &str = "codex.multi_agent.task.review_gate";
const TASK_CORRECTION_METRIC: &str = "codex.multi_agent.task.correction";
const TASK_WAIVER_METRIC: &str = "codex.multi_agent.task.waiver";
const TASK_VIOLATION_METRIC: &str = "codex.multi_agent.task.violation";
const TASK_OUTCOME_METRIC: &str = "codex.multi_agent.task.outcome";
const TASK_TERMINAL_STATE_METRIC: &str = "codex.multi_agent.task.terminal_state";

const ASSIGNMENT_KIND_TAG: &str = "assignment_kind";
const CAPABILITY_TAG: &str = "capability";
const OUTCOME_TAG: &str = "outcome";
const PHASE_TAG: &str = "phase";

impl TaskMetrics {

    pub(super) fn evaluate_with_concurrency_totals(
        input: TaskMetricInput,
        active_time: Duration,
        capacity_time: Duration,
    ) -> Result<Self, MetricsError> {
        if input.kind_usage.len() > MAX_METRIC_ROWS {
            return Err(MetricsError::TooManyRows);
        }
        if input.coordinator_zero_active_time > input.duration {
            return Err(MetricsError::InvalidCoordinatorZeroActiveTime);
        }
        if input
            .acceptance_first_pass_closed
            .is_some_and(|closed| closed > input.acceptance_final_closed)
            || input.acceptance_final_closed > input.acceptance_total
        {
            return Err(MetricsError::InvalidAcceptanceClosure);
        }

        let mut total_usage = UsageTotals::default();
        let mut usage_by_kind = BTreeMap::<KindCapability, UsageTotals>::new();
        for usage in input.kind_usage {
            let totals = usage_by_kind
                .entry(KindCapability {
                    assignment_kind: usage.assignment_kind,
                    capability: usage.capability,
                })
                .or_default();
            add_usage(totals, usage.tokens, usage.calls)?;
            add_usage(&mut total_usage, usage.tokens, usage.calls)?;
        }

        Ok(Self {
            duration: input.duration,
            coordinator_zero_active_time: input.coordinator_zero_active_time,
            coordinator_zero_active_basis_points: ratio(
                input.coordinator_zero_active_time.as_nanos(),
                input.duration.as_nanos(),
            ),
            usage_by_kind,
            concurrency_utilization_basis_points: ratio(
                active_time.as_nanos(),
                capacity_time.as_nanos(),
            ),
            first_pass_acceptance_basis_points: input
                .acceptance_first_pass_closed
                .map(|closed| ratio(u128::from(closed), u128::from(input.acceptance_total))),
            final_acceptance_basis_points: ratio(
                u128::from(input.acceptance_final_closed),
                u128::from(input.acceptance_total),
            ),
            read_scope_overlap: input.read_scope_overlap,
            conflicts: input.conflicts,
            drift: input.drift,
            review_gate_status: input.review_gate_status,
            corrections: input.corrections,
            waivers: input.waivers,
            violations: input.violations,
            final_outcome: input.final_outcome,
        })
    }

    /// Emit a terminal metric set. This is private so callers must pass through the recorder's
    /// emit-once terminal transition.
    fn emit(
        &self,
        session_telemetry: &SessionTelemetry,
        usage_history_partial: bool,
        usage_recording_gap: bool,
    ) {
        let outcome = self.final_outcome.as_str();
        let outcome_tags = [(OUTCOME_TAG, outcome)];
        // Keep the original series comparable even for consumers that aggregate
        // across every tag. A recreated runtime knows only its local interval.
        let history_series = |observed, partial| {
            if usage_history_partial { partial } else { observed }
        };
        session_telemetry.record_duration(
            history_series(
                TASK_DURATION_METRIC,
                "codex.multi_agent.task.partial_process_history.duration_ms",
            ),
            self.duration,
            &outcome_tags,
        );
        session_telemetry.record_duration(
            history_series(
                TASK_COORDINATOR_ZERO_ACTIVE_DURATION_METRIC,
                "codex.multi_agent.task.partial_process_history.coordinator_zero_active.duration_ms",
            ),
            self.coordinator_zero_active_time,
            &outcome_tags,
        );
        session_telemetry.histogram(
            history_series(
                TASK_COORDINATOR_ZERO_ACTIVE_RATIO_METRIC,
                "codex.multi_agent.task.partial_process_history.coordinator_zero_active.basis_points",
            ),
            i64::from(self.coordinator_zero_active_basis_points),
            &outcome_tags,
        );
        session_telemetry.histogram(
            history_series(
                TASK_CONCURRENCY_UTILIZATION_METRIC,
                "codex.multi_agent.task.partial_process_history.concurrency_utilization.basis_points",
            ),
            i64::from(self.concurrency_utilization_basis_points),
            &[],
        );

        let token_usage_metric = history_series(
            TASK_TOKEN_USAGE_METRIC,
            "codex.multi_agent.task.partial_process_history.token_usage",
        );
        let inference_calls_metric = history_series(
            TASK_INFERENCE_CALLS_METRIC,
            "codex.multi_agent.task.partial_process_history.inference_calls",
        );
        // A lost delta invalidates the task usage subtotal, not the unrelated
        // timing or outcome series.
        for (kind_capability, usage) in self.usage_by_kind.iter().filter(|_| !usage_recording_gap) {
            let tags = [
                (ASSIGNMENT_KIND_TAG, assignment_kind_label(kind_capability.assignment_kind)),
                (CAPABILITY_TAG, kind_capability.capability.as_str()),
            ];
            // Report the provider-reported total and each class separately. A single
            // collapsed scalar cannot distinguish a child that re-read the repository
            // from one that reused a cached prompt prefix.
            let [(_, total), classes @ ..] = usage.tokens.known_classes();
            if let Some(total) = total {
                session_telemetry.histogram(
                    token_usage_metric,
                    saturating_metric_value(total),
                    &tags,
                );
            }
            for (token_class, value) in classes {
                let Some(value) = value else { continue };
                session_telemetry.histogram(
                    token_usage_metric,
                    saturating_metric_value(value),
                    &[
                        (ASSIGNMENT_KIND_TAG, assignment_kind_label(kind_capability.assignment_kind)),
                        (CAPABILITY_TAG, kind_capability.capability.as_str()),
                        (TOKEN_CLASS_TAG, token_class),
                    ],
                );
            }
            session_telemetry.histogram(
                inference_calls_metric,
                saturating_metric_value(usage.calls),
                &tags,
            );
        }

        if let Some(closure) = self.first_pass_acceptance_basis_points {
            session_telemetry.histogram(
                TASK_ACCEPTANCE_CLOSURE_METRIC,
                i64::from(closure),
                &[(PHASE_TAG, "first_pass")],
            );
        }
        session_telemetry.histogram(
            TASK_ACCEPTANCE_CLOSURE_METRIC,
            i64::from(self.final_acceptance_basis_points),
            &[(PHASE_TAG, "final")],
        );
        if let Some(read_scope_overlap) = self.read_scope_overlap {
            session_telemetry.histogram(
                TASK_READ_SCOPE_OVERLAP_METRIC,
                i64::from(read_scope_overlap),
                &[],
            );
        }
        session_telemetry.histogram(TASK_CONFLICT_METRIC, i64::from(self.conflicts), &[]);
        session_telemetry.histogram(TASK_DRIFT_METRIC, i64::from(self.drift), &[]);
        if let Some(status) = self.review_gate_status {
            session_telemetry.counter(
                TASK_REVIEW_GATE_METRIC,
                1,
                &[("status", review_gate_status_label(status))],
            );
        }
        session_telemetry.histogram(TASK_CORRECTION_METRIC, i64::from(self.corrections), &[]);
        session_telemetry.histogram(TASK_WAIVER_METRIC, i64::from(self.waivers), &[]);
        session_telemetry.histogram(TASK_VIOLATION_METRIC, i64::from(self.violations), &[]);
        session_telemetry.counter(TASK_OUTCOME_METRIC, 1, &outcome_tags);
    }
}

impl TerminalTaskMetrics {
    pub(in crate::agent) fn emit(self, session_telemetry: &SessionTelemetry) {
        self.metrics.emit(
            session_telemetry,
            self.usage_history_partial,
            self.usage_recording_gap,
        );
        session_telemetry.counter(
            TASK_TERMINAL_STATE_METRIC,
            1,
            &[
                ("state", attempt_state_metric_label(self.state)),
                (
                    "usage_scope",
                    if self.usage_recording_gap {
                        "partial_recording"
                    } else if self.usage_history_partial {
                        "partial_process_history"
                    } else {
                        "observed_attempt_deltas"
                    },
                ),
            ],
        );
    }
}

const fn attempt_state_metric_label(state: AttemptState) -> &'static str {
    match state {
        AttemptState::Active => "active",
        AttemptState::Completed => "completed",
        AttemptState::NeedsMain => "needs_main",
        AttemptState::Violated => "violated",
        AttemptState::Abandoned => "abandoned",
    }
}

fn saturating_metric_value(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn ratio(numerator: u128, denominator: u128) -> u16 {
    if denominator == 0 {
        0
    } else {
        numerator
            .saturating_mul(10_000)
            .div_euclid(denominator)
            .min(10_000) as u16
    }
}
