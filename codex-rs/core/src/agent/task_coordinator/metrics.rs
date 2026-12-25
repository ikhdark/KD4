use super::*;
use codex_agent_task_store::Assignment;
use codex_agent_task_store::ObservationKind;
use codex_otel::SessionTelemetry;
use super::super::task_metrics::MetricsError;
use super::super::task_metrics::TASK_FIRST_MEANINGFUL_PROGRESS_DURATION_METRIC;
use super::super::task_metrics::terminal_metrics_ready;
use chrono::DateTime;
use chrono::Utc;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AttemptId;
use codex_protocol::ThreadId;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use super::super::task_metrics::TaskMetricRuntime;
use super::super::task_metrics::TerminalMetricFacts;
use tracing::warn;

impl AgentTaskCoordinator {
    pub(crate) fn initialize_metric_capacity(&self, max_threads: usize) {
        let capacity = u32::try_from(max_threads).unwrap_or(u32::MAX).max(1);
        let mut metrics = self
            .metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        metrics.configured_capacity.get_or_insert(capacity);
    }

    pub(crate) fn record_first_meaningful_progress_once(
        &self,
        attempt_id: AttemptId,
        kind: ObservationKind,
        task_started_at: &DateTime<Utc>,
        progress_created_at: &DateTime<Utc>,
        session_telemetry: &SessionTelemetry,
    ) -> bool {
        if !kind.is_meaningful_progress() {
            return false;
        }
        let mut metrics = self
            .metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !metrics.first_progress_attempts.insert(attempt_id) {
            return false;
        }
        drop(metrics);
        session_telemetry.counter(
            "codex.multi_agent.first_meaningful_progress",
            1,
            &[("kind", kind.as_str())],
        );
        // These are persisted UTC timestamps, possibly from different
        // processes. A backward wall-clock adjustment is not zero latency.
        if let Ok(duration) = progress_created_at
            .signed_duration_since(task_started_at)
            .to_std()
        {
            session_telemetry.record_duration(
                TASK_FIRST_MEANINGFUL_PROGRESS_DURATION_METRIC,
                duration,
                &[("kind", kind.as_str())],
            );
        }
        true
    }

    pub(crate) fn record_root_receipt_hydration_once(
        &self,
        attempt_id: AttemptId,
        session_telemetry: &SessionTelemetry,
    ) -> bool {
        let mut metrics = self
            .metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !metrics.hydrated_receipt_attempts.insert(attempt_id) {
            return false;
        }
        drop(metrics);
        session_telemetry.counter(
            "codex.multi_agent.root_evidence_hydration",
            1,
            &[("evidence", "sealed_child_receipt")],
        );
        true
    }

    pub(crate) fn record_task_usage_for_turn(
        &self,
        thread_id: ThreadId,
        turn: &crate::session::turn_context::TurnContext,
        tokens: crate::agent::task_metrics::TokenClassTotals,
        calls: u64,
    ) {
        let mut metrics = self
            .metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let TaskMetricIndex {
            live_usage,
            runtimes,
            ..
        } = &mut *metrics;
        let Some(usage) = live_usage.get_mut(&(thread_id, turn.sub_id.clone())) else {
            // No captured task owns this turn. Never borrow a later path binding.
            return;
        };
        let (assignment_id, attempt_id) = (usage.assignment_id, usage.attempt_id);
        // The runtime aggregates successive attempts of this same assignment.
        // It cannot retire while any captured turn still owns unsettled usage.
        let Some(runtime) = runtimes.get_mut(&assignment_id) else {
            usage.runtime_unavailable = true;
            return;
        };
        let result = runtime.record_usage(tokens, calls);
        drop(metrics);
        if let Err(error) = result {
            warn!(target: "codex_core::agent::task_coordinator", %assignment_id, %attempt_id, ?error, "failed to record typed-task token usage");
        }
    }

    /// Non-regular tasks (including standalone compaction) capture accounting
    /// identity before starting, without changing their tool/terminal authority.
    pub(crate) fn begin_task_usage(
        &self,
        thread_id: ThreadId,
        turn: &crate::session::turn_context::TurnContext,
    ) {
        if let Some(binding) = self.binding_for_source(&turn.session_source)
            .filter(|binding| binding.thread_id.as_deref() == Some(thread_id.to_string().as_str()))
        {
            self.register_task_usage(thread_id, turn, &binding);
        }
    }

    pub(super) fn register_task_usage(
        &self,
        thread_id: ThreadId,
        turn: &crate::session::turn_context::TurnContext,
        binding: &AgentTaskBinding,
    ) {
        self.metrics.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .live_usage.entry((thread_id, turn.sub_id.clone())).or_insert(LiveTaskUsage {
                assignment_id: binding.assignment_id,
                attempt_id: binding.attempt_id,
                worker_stopped: false,
                final_usage_settled: false,
                runtime_unavailable: false,
            });
    }

    pub(crate) async fn finish_task_usage(
        &self,
        thread_id: ThreadId,
        turn_id: &str,
        worker_stopped: bool,
        session_telemetry: &SessionTelemetry,
    ) {
        let (assignment_id, pending, missing_runtime) = {
            let mut metrics = self.metrics.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let key = (thread_id, turn_id.to_owned());
            let Some(usage) = metrics.live_usage.get_mut(&key) else {
                return;
            };
            if worker_stopped {
                usage.worker_stopped = true;
            } else {
                usage.final_usage_settled = true;
            }
            if !usage.worker_stopped || !usage.final_usage_settled {
                return;
            }
            let assignment_id = usage.assignment_id;
            let mut missing_runtime = usage.runtime_unavailable;
            metrics.live_usage.remove(&key);
            // Transfer the gap before releasing the usage fence. If no runtime
            // could be restored, emit the gap without a subtotal.
            if missing_runtime && let Some(runtime) = metrics.runtimes.get_mut(&assignment_id) {
                runtime.mark_usage_recording_gap();
                missing_runtime = false;
            }
            let pending = metrics.pending_terminal_metrics.get(&assignment_id).copied()
                .filter(|_| !metrics.live_usage.values().any(|usage| usage.assignment_id == assignment_id));
            (assignment_id, pending, missing_runtime)
        };
        if missing_runtime {
            super::super::task_metrics::emit_task_usage_runtime_unavailable(session_telemetry);
        }
        let Some(pending) = pending else {
            return;
        };
        if let Some(facts) = pending.ready_facts {
            self.emit_terminal_metric_facts(assignment_id, pending.attempt_id, facts, session_telemetry);
            return;
        }
        // Abandonment can install the fence before a ready snapshot is loaded.
        match self.get_agent_task(assignment_id, Some(0)).await {
            Ok(task) if task.current_attempt.attempt_id == pending.attempt_id => {
                self.emit_terminal_metrics_from_snapshot(&task, session_telemetry);
            }
            Ok(_) => {}
            Err(error) => warn!(target: "codex_core::agent::task_coordinator", %assignment_id, %error, "failed to resume deferred terminal task metrics"),
        }
    }

    pub(crate) fn mark_task_inactive(&self, assignment_id: AssignmentId, attempt_id: AttemptId) {
        self.set_task_metric_active(assignment_id, attempt_id, false);
    }

    pub(crate) fn mark_attempt_abandoned(&self, assignment_id: AssignmentId, attempt_id: AttemptId) {
        self.mark_attempt_terminal_inner(assignment_id, attempt_id, /*abandoned*/ true);
    }

    pub(crate) fn mark_attempt_terminal(&self, assignment_id: AssignmentId, attempt_id: AttemptId) {
        self.mark_attempt_terminal_inner(assignment_id, attempt_id, /*abandoned*/ false);
    }

    /// Live hint only: the tracked attempt and whether it reached a terminal
    /// boundary. `None` after the runtime was finalized or never created; the
    /// durable task stays the authority for any decision.
    pub(crate) fn tracked_attempt_terminal(&self, assignment_id: AssignmentId) -> Option<(AttemptId, bool)> {
        self.metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .runtimes
            .get(&assignment_id)
            .map(|runtime| (runtime.attempt_id, runtime.terminal))
    }

    fn mark_attempt_terminal_inner(&self, assignment_id: AssignmentId, attempt_id: AttemptId, abandoned: bool) {
        let mut metrics = self
            .metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(runtime) = metrics.runtimes.get_mut(&assignment_id) else {
            return;
        };
        if runtime.attempt_id != attempt_id {
            return;
        }
        runtime.terminal = true;
        if abandoned && metrics.live_usage.values().any(|usage| usage.assignment_id == assignment_id) {
            metrics.pending_terminal_metrics.entry(assignment_id).or_insert(PendingTerminalMetrics {
                attempt_id,
                ready_facts: None,
            });
        }
        if metrics.active.remove(&assignment_id) {
            let errors = transition_metric_runtimes(&mut metrics);
            drop(metrics);
            warn_metric_transition_errors(errors);
        }
    }

    pub(crate) fn has_task_metric_runtime(&self, assignment_id: AssignmentId) -> bool {
        self.metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .runtimes
            .contains_key(&assignment_id)
    }

    pub(crate) async fn maybe_emit_terminal_metrics(
        &self,
        assignment_id: AssignmentId,
        session_telemetry: &SessionTelemetry,
    ) {
        if !self.has_task_metric_runtime(assignment_id) {
            return;
        }
        let task = match self.get_agent_task(assignment_id, Some(0)).await {
            Ok(task) => task,
            Err(error) => {
                warn!(target: "codex_core::agent::task_coordinator",
                    %assignment_id,
                    ?error,
                    "failed to load typed task for terminal metrics"
                );
                return;
            }
        };
        self.emit_terminal_metrics_from_snapshot(&task, session_telemetry);
    }

    /// The caller may already own the sealed outcome used for parent delivery.
    /// Reuse that snapshot, not a second store read; attempt/readiness and
    /// exactly-once runtime retirement checks still apply below.
    pub(crate) fn emit_terminal_metrics_from_snapshot(
        &self,
        task: &AgentTask,
        session_telemetry: &SessionTelemetry,
    ) {
        if terminal_metrics_ready(task) {
            self.emit_terminal_metric_facts(
                task.assignment.assignment_id,
                task.current_attempt.attempt_id,
                TerminalMetricFacts::capture(task),
                session_telemetry,
            );
        }
    }

    fn emit_terminal_metric_facts(
        &self,
        assignment_id: AssignmentId,
        attempt_id: AttemptId,
        facts: TerminalMetricFacts,
        session_telemetry: &SessionTelemetry,
    ) {
        let mut metrics = self
            .metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !metrics.runtimes.get(&assignment_id).is_some_and(|runtime| {
            runtime.attempt_id == attempt_id && runtime.terminal
        }) {
            return;
        }
        if metrics.live_usage.values().any(|usage| usage.assignment_id == assignment_id) {
            metrics.pending_terminal_metrics.insert(assignment_id, PendingTerminalMetrics {
                attempt_id,
                ready_facts: Some(facts),
            });
            return;
        }
        let Some(mut runtime) = metrics.runtimes.remove(&assignment_id) else {
            return;
        };
        let transition_errors = if metrics.active.remove(&assignment_id) {
            transition_metric_runtimes(&mut metrics)
        } else {
            Vec::new()
        };
        let result = runtime.finish(facts);
        if result.is_err() {
            metrics.runtimes.insert(assignment_id, runtime);
        } else {
            metrics.pending_terminal_metrics.remove(&assignment_id);
        }
        drop(metrics);
        warn_metric_transition_errors(transition_errors);
        match result {
            Ok(Some(finalized)) => finalized.emit(session_telemetry),
            Ok(None) => warn!(target: "codex_core::agent::task_coordinator", %assignment_id, "typed-task metrics were already terminal"),
            Err(error) => warn!(target: "codex_core::agent::task_coordinator",
                %assignment_id,
                ?error,
                "failed to emit terminal typed-task metrics"
            ),
        }
    }

    pub(super) fn activate_task_metric_attempt(&self, task: &AgentTask, restored_active_attempt: bool) {
        let mut metrics = self
            .metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let active_turns = saturating_active_turns(metrics.active.len());
        let capacity = metric_capacity(&metrics, active_turns);
        // Only new deltas enter a recreated recorder. Previous emitted attempts
        // are not replayed, including when this coordinator was restored.
        if let std::collections::hash_map::Entry::Vacant(entry) =
            metrics.runtimes.entry(task.assignment.assignment_id)
        {
            match TaskMetricRuntime::new(
                &task.assignment,
                task.current_attempt.attempt_id,
                active_turns,
                capacity,
            ) {
                Ok(runtime) => {
                    entry.insert(runtime);
                }
                Err(error) => {
                    drop(metrics);
                    warn!(target: "codex_core::agent::task_coordinator", ?error, "failed to recreate task metrics");
                    return;
                }
            }
        }
        let Some(runtime) = metrics.runtimes.get_mut(&task.assignment.assignment_id) else {
            return;
        };
        if runtime.attempt_id != task.current_attempt.attempt_id || runtime.terminal {
            return;
        }
        runtime.usage_history_partial |= restored_active_attempt;
        if metrics.active.insert(task.assignment.assignment_id) {
            let errors = transition_metric_runtimes(&mut metrics);
            drop(metrics);
            warn_metric_transition_errors(errors);
        }
    }

    pub(super) fn start_task_metrics(&self, assignment: &Assignment, attempt_id: AttemptId) {
        let mut metrics = self
            .metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let active_turns = saturating_active_turns(metrics.active.len());
        let capacity = metric_capacity(&metrics, active_turns);
        match TaskMetricRuntime::new(assignment, attempt_id, active_turns, capacity) {
            Ok(runtime) => {
                metrics.runtimes.insert(assignment.assignment_id, runtime);
            }
            Err(error) => {
                drop(metrics);
                warn!(target: "codex_core::agent::task_coordinator",
                    assignment_id = %assignment.assignment_id,
                    ?error,
                    "failed to initialize typed-task metrics"
                );
            }
        }
    }

    // Call only for a successor selected by the durable binding mutation, while
    // holding binding_updates. Keep all un-emitted assignment totals intact.
    pub(super) fn advance_task_metric_attempt(&self, assignment_id: AssignmentId, attempt_id: AttemptId) {
        let mut metrics = self
            .metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(runtime) = metrics.runtimes.get_mut(&assignment_id) else {
            return;
        };
        if runtime.attempt_id != attempt_id {
            runtime.attempt_id = attempt_id;
            runtime.terminal = false;
            metrics.pending_terminal_metrics.remove(&assignment_id);
        }
        if metrics.runtimes.get(&assignment_id).is_some_and(|runtime| !runtime.terminal)
            && metrics.active.insert(assignment_id)
        {
            let errors = transition_metric_runtimes(&mut metrics);
            drop(metrics);
            warn_metric_transition_errors(errors);
        }
    }

    pub(super) fn set_task_metric_active(
        &self,
        assignment_id: AssignmentId,
        attempt_id: AttemptId,
        active: bool,
    ) {
        let mut metrics = self
            .metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !metrics.runtimes.get(&assignment_id).is_some_and(|runtime| {
            runtime.attempt_id == attempt_id && (!active || !runtime.terminal)
        }) {
            return;
        }
        let changed = if active {
            metrics.active.insert(assignment_id)
        } else {
            metrics.active.remove(&assignment_id)
        };
        if changed {
            let errors = transition_metric_runtimes(&mut metrics);
            drop(metrics);
            warn_metric_transition_errors(errors);
        }
    }
}

fn transition_metric_runtimes(metrics: &mut TaskMetricIndex) -> Vec<(AssignmentId, MetricsError)> {
    let active_turns = saturating_active_turns(metrics.active.len());
    let capacity = metric_capacity(metrics, active_turns);
    metrics
        .runtimes
        .iter_mut()
        .filter_map(|(assignment_id, runtime)| {
            runtime.transition_concurrency(active_turns, capacity)
                .err()
                .map(|error| (*assignment_id, error))
        })
        .collect()
}

fn warn_metric_transition_errors(errors: Vec<(AssignmentId, MetricsError)>) {
    for (assignment_id, error) in errors {
        warn!(target: "codex_core::agent::task_coordinator",
            %assignment_id,
            ?error,
            "failed to update typed-task concurrency metrics"
        );
    }
}

fn saturating_active_turns(active: usize) -> u32 {
    u32::try_from(active).unwrap_or(u32::MAX)
}

fn metric_capacity(metrics: &TaskMetricIndex, active_turns: u32) -> u32 {
    metrics.configured_capacity.unwrap_or(1).max(active_turns)
}

#[derive(Default)]
pub(super) struct TaskMetricIndex {
    runtimes: HashMap<AssignmentId, TaskMetricRuntime>,
    active: HashSet<AssignmentId>,
    live_usage: HashMap<(ThreadId, String), LiveTaskUsage>,
    pending_terminal_metrics: HashMap<AssignmentId, PendingTerminalMetrics>,
    first_progress_attempts: AttemptDiagnosticWindow,
    hydrated_receipt_attempts: AttemptDiagnosticWindow,
    configured_capacity: Option<u32>,
}

#[derive(Clone, Copy)]
pub(super) struct PendingTerminalMetrics {
    attempt_id: AttemptId,
    ready_facts: Option<TerminalMetricFacts>,
}

pub(super) struct LiveTaskUsage {
    assignment_id: AssignmentId,
    attempt_id: AttemptId,
    worker_stopped: bool,
    final_usage_settled: bool,
    runtime_unavailable: bool,
}

const MAX_DIAGNOSTIC_ATTEMPT_IDENTITIES: usize = 4_096;

/// Keep the newest observed UUIDv7 attempt IDs. A delayed ID at or below the
/// retired floor is skipped rather than counted again after eviction.
#[derive(Default)]
struct AttemptDiagnosticWindow {
    recent: BTreeSet<AttemptId>,
    retired_through: Option<AttemptId>,
}

impl AttemptDiagnosticWindow {
    pub(super) fn insert(&mut self, attempt_id: AttemptId) -> bool {
        if self.retired_through.is_some_and(|floor| attempt_id <= floor)
            || !self.recent.insert(attempt_id)
        {
            return false;
        }
        if self.recent.len() > MAX_DIAGNOSTIC_ATTEMPT_IDENTITIES {
            self.retired_through = self.recent.pop_first();
        }
        true
    }
}
