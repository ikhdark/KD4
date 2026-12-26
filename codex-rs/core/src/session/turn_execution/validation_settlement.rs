//! Owns settling validation checks from their launch to their terminal result.

use codex_tools::ToolOutput;
use crate::session::turn_execution::SamplingRequestSignalCollector;
use crate::session::turn_execution::SamplingRequestSignalState;
use crate::session::turn_execution::SamplingToolOutcome;
use crate::session::turn_execution::SamplingToolOutcomeKind;
use crate::session::turn_execution::TurnExecutionControl;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ValidationLaunch {
    process: u64,
    execution_order: (u64, u64),
}

#[derive(Clone, Debug)]
pub(super) struct PendingValidation {
    execution_order: (u64, u64),
    pub(super) check: String,
    compilation_scope: Option<crate::validation::CompilationCheckScope>,
}

impl TurnExecutionControl {
    pub(crate) fn settle(
        &mut self,
        collector: &SamplingRequestSignalCollector,
        background_completions: &[(u32, crate::tools::context::ExecCommandToolOutput)],
    ) -> bool {
        // Do not turn automatic collection into a sampled call, wait result,
        // or a validation launch. Its owner signal is eligible only for an
        // already tracked process, after ordered history accepted the receipt.
        let background_outcomes = background_completions.iter()
            .filter_map(|(id, output)| {
                let mut signal = output.sampling_request_signal()?;
                signal["collected_command_passed"].as_bool()?;
                signal["observed_process_id"] = serde_json::json!(id);
                Some(SamplingToolOutcome::from_signal(
                    u64::MAX,
                    output.outcome_context(),
                    None,
                    Some(&signal),
                ))
            })
            .collect::<Vec<_>>();
        // Keep only the latest terminal observation for each check in this turn.
        let mut state = collector.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        state.settled = true;
        let fresh_failure = self.settle_late_commands();
        let mut outcomes = state.outcomes.iter().collect::<Vec<_>>();
        outcomes.sort_by_key(|outcome| outcome.ordinal);
        outcomes.extend(background_outcomes.iter());
        fresh_failure | self.settle_outcomes(collector.request_ordinal, &state, outcomes)
    }

    pub(crate) fn settle_late_commands(&mut self) -> bool {
        let mut fresh_failure = false;
        let late = std::mem::take(&mut *self.late_commands.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner));
        for (request, original, index) in late {
            let original = original.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            fresh_failure |= self.settle_outcomes(request, &original, std::iter::once(&original.outcomes[index]));
        }
        fresh_failure
    }

    fn settle_outcomes<'a>(
        &mut self,
        request: u64,
        state: &SamplingRequestSignalState,
        outcomes: impl IntoIterator<Item = &'a SamplingToolOutcome>,
    ) -> bool {
        let mut fresh_failure = false;
        for outcome in outcomes {
            let source_read = state.structured_actions.get(&outcome.ordinal).is_some_and(|action| {
                matches!(action.class, crate::session::turn_execution::StructuredActionClass::BroadSource
                    | crate::session::turn_execution::StructuredActionClass::PreciseSource)
            });
            if let Some(id) = outcome.background_process_id
                && !state.process_monitor_ordinals.contains(&outcome.ordinal)
            {
                self.pending_command_collections.insert(id, source_read);
            }
            // A nonterminal poll carries the launch's validation metadata
            // too. It must not move that launch past a newer execution.
            if outcome.background_process_id.is_some_and(|id| self.pending_validation_processes.contains_key(&id)) {
                continue;
            }
            let pending = outcome.observed_process_id
                .and_then(|id| self.pending_validation_processes.get(&id).cloned());
            // Only the first collection of a launch in this turn can
            // establish new failure evidence. Ordinary commands count
            // for rework, but never acquire a validation identity here.
            let original_source = outcome.observed_process_id
                .and_then(|id| self.pending_command_collections.remove(&id));
            if outcome.observed_process_id.is_some() && original_source.is_none() && pending.is_none()
            {
                continue;
            }
            // A search miss, rejected patch or repeated diagnosis is not
            // external evidence that a previous edit needs correction.
            let fresh = !outcome.failure_diagnosis_reused
                && !outcome.failure_repeats_unchanged_attempt
                && !outcome.compilation_evidence_reused;
            // Only ordinary commands bypass the validation launch-order
            // and covering-pass checks below when establishing rework.
            let check = pending.as_ref().map(|pending| pending.check.clone()).or_else(|| {
                if outcome.observed_process_id.is_some()
                    || !state.validation_ordinals.contains(&outcome.ordinal)
                {
                    return None;
                }
                state.validation_check_identities.get(&outcome.ordinal).cloned()
            });
            if check.is_none() && fresh && outcome.kind == SamplingToolOutcomeKind::Failure
                && outcome.collected_command_passed == Some(false)
                && !original_source.unwrap_or(source_read)
            {
                fresh_failure = true;
            }
            if let Some(check) = check {
                // A covering pass may settle a failed check, but it cannot
                // reconstruct the earlier command log in this turn.
                self.validation_log_capture_incomplete |= outcome.command_log_capture_incomplete;
                let order = pending.as_ref().map(|pending| pending.execution_order)
                    .unwrap_or((request, outcome.ordinal));
                if pending.is_none()
                    && self.validation_check_orders.get(&check).is_none_or(|previous| *previous <= order)
                    && let Some(description) = state.validation_check_descriptions.get(&outcome.ordinal)
                {
                    let call = state.call_for_ordinal(outcome.ordinal).map(String::as_str).unwrap_or("unavailable");
                    self.validation_check_descriptions.insert(check.clone(), format!("call {call}; {description}"));
                    if let Some(label) = state.validation_check_labels.get(&outcome.ordinal) {
                        self.validation_check_labels.insert(check.clone(), label.clone());
                    }
                }
                let compilation_scope = pending.as_ref()
                    .map(|pending| pending.compilation_scope.clone())
                    .unwrap_or_else(|| state.compilation_check_scopes.get(&outcome.ordinal).cloned());
                if let Some(id) = outcome.background_process_id {
                    self.pending_validation_processes.insert(id, PendingValidation {
                        execution_order: order,
                        check,
                        compilation_scope,
                    });
                    continue;
                }
                if self.validation_check_orders.get(&check).is_none_or(|previous| *previous <= order)
                    && matches!(outcome.kind, SamplingToolOutcomeKind::Success
                        | SamplingToolOutcomeKind::Failure | SamplingToolOutcomeKind::Timeout
                        | SamplingToolOutcomeKind::RecoverableCancellation)
                {
                    self.validation_check_orders.insert(check.clone(), order);
                    if let Some(scope) = compilation_scope.as_ref() {
                        self.compilation_check_scopes.insert(check.clone(), scope.clone());
                    } else {
                        self.compilation_check_scopes.remove(&check);
                    }
                    let passed = outcome.collected_command_passed
                        .unwrap_or(outcome.kind == SamplingToolOutcomeKind::Success);
                    if passed {
                        self.failed_validation_checks.remove(&check);
                        if let Some(scope) = compilation_scope.as_ref() {
                            self.successful_compilation_scopes.entry(scope.clone())
                                .and_modify(|previous| *previous = (*previous).max(order))
                                .or_insert(order);
                            // Only a later covering terminal pass resolves
                            // this obligation. Exact failures/receipts stay
                            // in tool history and replay remains unchanged.
                            self.failed_validation_checks.retain(|failed| {
                                !self.compilation_check_scopes.get(failed)
                                    .is_some_and(|earlier| scope.covers(earlier)
                                        && self.validation_check_orders.get(failed)
                                            .is_some_and(|previous| *previous <= order))
                            });
                        }
                    } else {
                        // A delayed poll of an older launch must not
                        // resurrect a failure covered by a later pass.
                        let covered = compilation_scope.as_ref().is_some_and(|scope|
                            self.successful_compilation_scopes.iter().any(|(successful, previous)|
                                successful.covers(scope) && *previous >= order));
                        if !covered {
                            fresh_failure |= fresh;
                            self.failed_validation_checks.insert(check.clone());
                        }
                        if let Some(excerpt) = &outcome.validation_failure_excerpt {
                            self.validation_check_descriptions.entry(check).or_default()
                                .push_str(&format!("; result: {excerpt}"));
                        }
                    }
                }
            }
            if outcome.kind != SamplingToolOutcomeKind::Yielded
                && let Some(id) = outcome.observed_process_id
            {
                self.pending_validation_processes.remove(&id);
            }
        }
        fresh_failure
    }
}

impl TurnExecutionControl {
    pub(crate) fn has_pending_validation_for_stop(&self) -> bool {
        !self.pending_validation_processes.is_empty()
    }

    pub(crate) fn pending_validation_launches(&self) -> Vec<ValidationLaunch> {
        self.pending_validation_processes.iter().map(|(&process, pending)| ValidationLaunch {
            process,
            execution_order: pending.execution_order,
        }).collect()
    }

    pub(crate) fn pending_validation_process_ids(&self) -> Vec<u32> {
        self.pending_validation_processes.keys().filter_map(|id| u32::try_from(*id).ok()).collect()
    }

    pub(crate) fn has_pending_command_collections(&self) -> bool {
        !self.pending_command_collections.is_empty() || !self.pending_validation_processes.is_empty()
    }

    pub(crate) fn pending_command_process_ids(&self) -> Vec<u32> {
        self.pending_validation_processes
            .keys()
            .chain(self.pending_command_collections.keys())
            .filter_map(|id| u32::try_from(*id).ok())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    pub(crate) fn settle_pre_capture_commands(
        &mut self,
        receipts: &[(u32, crate::tools::context::ExecCommandToolOutput)],
    ) -> bool {
        if !receipts.is_empty() {
            // The new provider request has not run any tools. Settle only
            // observations of the original launches tracked on this turn.
            return self.settle(&SamplingRequestSignalCollector::default(), receipts);
        }
        false
    }
}
