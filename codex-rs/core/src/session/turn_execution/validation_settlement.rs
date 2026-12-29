//! Owns settling the commands of a turn, and the checks in them, from their launch to their
//! terminal result.

use codex_command_analysis::checks::CommandChecks;
use codex_tools::ToolOutput;
use crate::session::turn_execution::SamplingRequestSignalCollector;
use crate::session::turn_execution::SamplingRequestSignalState;
use crate::session::turn_execution::SamplingToolOutcome;
use crate::session::turn_execution::SamplingToolOutcomeKind;
use crate::session::turn_execution::TurnExecutionControl;
use super::turn_checks::FIRST_REQUEST;
use super::turn_checks::LaunchedChecks;

/// A launched command whose result this turn has not collected.
pub(super) struct RunningCommand {
    reads_source: bool,
    checks: Option<LaunchedChecks>,
}

impl RunningCommand {
    fn launched(request: u64, state: &SamplingRequestSignalState, outcome: &SamplingToolOutcome) -> Self {
        let ordinal = outcome.ordinal;
        Self {
            reads_source: state.structured_actions.get(&ordinal).is_some_and(|action| action.class.reads_source()),
            checks: state.command_checks.get(&ordinal).map(|checks| LaunchedChecks {
                order: (request, ordinal),
                call_id: state.call_for_ordinal(ordinal).cloned(),
                checks: checks.clone(),
            }),
        }
    }

    fn left_by_earlier_turn(place: u64, call_id: String, checks: Option<CommandChecks>) -> Self {
        let order = (FIRST_REQUEST - 1, place);
        Self {
            reads_source: false,
            checks: checks.map(|checks| LaunchedChecks { order, call_id: Some(call_id), checks }),
        }
    }

    fn checks(&self) -> Option<&CommandChecks> {
        self.checks.as_ref().map(|launch| &launch.checks).filter(|checks| checks.has_checks())
    }
}

impl TurnExecutionControl {
    /// `commands` in the order of their launch: process, call and checks of each.
    pub(crate) fn with_earlier_commands(
        mut self,
        commands: Vec<(u32, String, Option<CommandChecks>)>,
    ) -> Self {
        self.earlier_commands = (0..).zip(commands)
            .map(|(place, (process, call_id, checks))| {
                (u64::from(process), RunningCommand::left_by_earlier_turn(place, call_id, checks))
            })
            .collect();
        self
    }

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

    /// Whether a command failed in a way that nothing before it had shown.
    fn settle_outcomes<'a>(
        &mut self,
        request: u64,
        state: &SamplingRequestSignalState,
        outcomes: impl IntoIterator<Item = &'a SamplingToolOutcome>,
    ) -> bool {
        let mut fresh_failure = false;
        for outcome in outcomes {
            if let Some(id) = outcome.background_process_id {
                // A poll of a command that still runs does not launch it again.
                if !state.process_monitor_ordinals.contains(&outcome.ordinal) {
                    self.running_commands.entry(id)
                        .or_insert_with(|| RunningCommand::launched(request, state, outcome));
                }
                continue;
            }
            let command = match outcome.observed_process_id {
                // Only the first collection of a launch can establish new
                // failure evidence.
                Some(id) => match self.running_commands.remove(&id)
                    .or_else(|| self.earlier_commands.remove(&id))
                {
                    Some(command) => command,
                    None => continue,
                },
                None => RunningCommand::launched(request, state, outcome),
            };
            let Some(launch) = command.checks else {
                fresh_failure |= outcome.kind == SamplingToolOutcomeKind::Failure
                    && outcome.collected_command_passed == Some(false)
                    && !command.reads_source
                    && outcome.is_fresh_failure();
                continue;
            };
            if !matches!(outcome.kind, SamplingToolOutcomeKind::Success
                | SamplingToolOutcomeKind::Failure | SamplingToolOutcomeKind::Timeout
                | SamplingToolOutcomeKind::RecoverableCancellation)
            {
                continue;
            }
            // A later pass settles a failed check, but it does not bring back
            // the part of an earlier log that is missing.
            self.checks.log_incomplete |= outcome.command_log_capture_incomplete && launch.checks.has_checks();
            let passed = outcome.collected_command_passed
                .unwrap_or(outcome.kind == SamplingToolOutcomeKind::Success);
            let failure = (!passed).then(|| outcome.check_failure.clone().unwrap_or_default());
            fresh_failure |= self.checks.finish(launch, failure) && outcome.is_fresh_failure();
        }
        fresh_failure
    }

    fn running_checks(&self) -> impl Iterator<Item = (u64, &CommandChecks)> {
        self.running_commands.iter().filter_map(|(id, command)| Some((*id, command.checks()?)))
    }

    pub(crate) fn has_running_checks(&self) -> bool {
        self.running_checks().next().is_some()
    }

    pub(crate) fn running_check_ids(&self) -> Vec<u32> {
        self.running_checks().filter_map(|(id, _)| u32::try_from(id).ok()).collect()
    }

    /// The commands as a reader knows them, each one once.
    pub(crate) fn running_check_names(&self) -> Vec<String> {
        let names = self.running_checks().map(|(_, checks)| checks.to_string());
        names.collect::<std::collections::BTreeSet<_>>().into_iter().collect()
    }

    pub(crate) fn has_running_commands(&self) -> bool {
        !self.running_commands.is_empty()
    }

    pub(crate) fn running_command_ids(&self) -> Vec<u32> {
        self.running_commands.keys().filter_map(|id| u32::try_from(*id).ok()).collect()
    }

    /// Of this turn and of earlier ones.
    pub(crate) fn uncollected_command_ids(&self) -> Vec<u32> {
        self.running_commands.keys().chain(self.earlier_commands.keys())
            .filter_map(|id| u32::try_from(*id).ok()).collect()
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
