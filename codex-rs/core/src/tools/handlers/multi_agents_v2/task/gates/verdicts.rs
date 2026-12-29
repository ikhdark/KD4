//! Owns set_gate: the root's verdicts on one or several sealed attempts. All attempts are
//! checked before the first verdict is written.

use std::collections::BTreeSet;

use codex_protocol::tool_failure::ToolEffectsState;
use codex_tools::JsonToolOutput;

use super::*;
use crate::agent::task_coordinator::AgentTaskCoordinator;

pub(in super::super) const MAX_VERDICT_ATTEMPTS: usize = 16;
pub(in super::super) const MAX_ATTEMPT_VERDICTS: usize = GateKind::ALL.len();
/// The store opens gates as pending, and a waiver is its own operation.
pub(in super::super) const VERDICT_STATUSES: [GateStatus; 3] =
    [GateStatus::Passed, GateStatus::ChangesRequested, GateStatus::Failed];

const VERDICT_ARGUMENTS: &str = "Supply 1-16 attempts, one per assignment, each with one or two verdicts, one per gate, with status passed, changes_requested or failed.";
const _: () = assert!(MAX_VERDICT_ATTEMPTS == 16 && MAX_ATTEMPT_VERDICTS == 2);
const VERDICTS_FAILED: &str = "Some verdicts were not recorded. Inspect the rows, which keep the order of the call. Reconcile uncertain rows against the task. Never repeat recorded verdicts.";
const VERDICT_CANCELLED: &str = "The call was cancelled before this verdict was written.";
const RUN_BEFORE_VERDICT: &str = concat!(
    "Run the changed behavior on a real case, inspect its result, then record the verdict. ",
    "If no permitted run can reach it, leave verification open or explain why waiving the gate is safe. ",
    "A waiver is not verification.",
);

pub(in super::super) async fn handle_set_agent_gate(
    invocation: ToolInvocation,
) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    let ToolInvocation { session, step_context, payload, cancellation_token, .. } = invocation;
    let args: SetAgentGateArgs = parse_arguments(&function_arguments(payload)?)?;
    let attempts = args.checked()?;
    let coordinator = session.services.agent_control.task_coordinator();
    let actor = coordinator
        .root_actor()
        .map_err(|error| task_store_error(SET_AGENT_GATE_TOOL, error))?;
    let store = require_typed_store(coordinator, SET_AGENT_GATE_TOOL)?;

    let mut checked = Vec::with_capacity(attempts.len());
    for attempt in attempts {
        let check = if cancellation_token.is_cancelled() {
            Err(cancelled())
        } else {
            require_sealed_current_attempt(coordinator, &attempt).await
        };
        checked.push((attempt, check));
    }
    if let [(_, Err(refusal))] = checked.as_slice() {
        return Err(FunctionCallError::structured(refusal.clone()));
    }

    let mut settled = Settled::default();
    let mut rows = Vec::with_capacity(checked.len());
    for (AttemptVerdicts { assignment_id, expected_attempt_id, verdicts }, check) in checked {
        let outcome = match check {
            Err(tool_failure) => {
                settled.add(Err(&tool_failure));
                AttemptOutcome::Refused { tool_failure: Box::new(tool_failure) }
            }
            Ok(()) => {
                let mut results = Vec::with_capacity(verdicts.len());
                for Verdict { gate, status, reason } in verdicts {
                    let gap = if (gate, status) == (GateKind::Verification, GateStatus::Passed)
                        && !cancellation_token.is_cancelled()
                    {
                        crate::session::candidate::gap_of_attempt(
                            &session, &step_context.turn, assignment_id, expected_attempt_id,
                        ).await
                    } else {
                        None
                    };
                    let result = if cancellation_token.is_cancelled() {
                        Err(cancelled())
                    } else if let Some(gap) = gap {
                        Err(not_shown_to_run(&gap))
                    } else {
                        // The store still fences every write, including a correction between rows.
                        store
                            .set_agent_gate(actor.clone(), assignment_id, expected_attempt_id, gate, status, reason)
                            .await
                            .map_err(|error| {
                                gate_write_error(SET_AGENT_GATE_TOOL, assignment_id, expected_attempt_id, error).failure()
                            })
                    };
                    settled.add(result.as_ref().map(|_| ()));
                    let outcome = match result {
                        Ok(gate) => VerdictOutcome::Recorded(gate.status),
                        Err(tool_failure) => VerdictOutcome::ToolFailure(Box::new(tool_failure)),
                    };
                    results.push(VerdictRow { gate, outcome });
                }
                let telemetry = &step_context.turn.session_telemetry;
                let attempt = AttemptStanding::read(coordinator, assignment_id, telemetry).await;
                AttemptOutcome::Evaluated { results, attempt }
            }
        };
        rows.push(AttemptRow { assignment_id, expected_attempt_id, outcome });
    }

    let mut output = json!({ "attempts": rows });
    if settled.failed {
        let mut failure =
            ToolFailure::new(ToolFailureCode::Failed, VERDICTS_FAILED).with_completed_execution();
        failure.effects = settled.effects;
        output["tool_failure"] = json!(failure);
    }
    Ok(boxed_tool_output(JsonToolOutput::with_success(output, Some(!settled.failed))))
}

/// Nothing is written for a refused attempt, whatever its read reported.
async fn require_sealed_current_attempt(
    coordinator: &AgentTaskCoordinator,
    attempt: &AttemptVerdicts,
) -> Result<(), ToolFailure> {
    let AttemptVerdicts { assignment_id, expected_attempt_id, .. } = *attempt;
    let refusal = match coordinator.get_agent_task_authorization(assignment_id).await {
        Ok(task) if task.current_attempt.attempt_id != expected_attempt_id => gate_attempt_refusal(
            SET_AGENT_GATE_TOOL, assignment_id, expected_attempt_id,
            GateAttemptRefusal::Wrong { observed_current: Some(task.current_attempt.attempt_id) },
        ),
        Ok(task) if task.current_attempt.sealed_at.is_none() => gate_attempt_refusal(
            SET_AGENT_GATE_TOOL, assignment_id, expected_attempt_id, GateAttemptRefusal::Unsealed,
        ),
        Ok(_) => return Ok(()),
        Err(error) => task_store_error(SET_AGENT_GATE_TOOL, error),
    };
    let mut failure = refusal.failure();
    failure.effects = ToolEffectsState::None;
    Err(failure)
}

fn cancelled() -> ToolFailure {
    ToolFailure::no_effects(ToolFailureCode::Cancelled, VERDICT_CANCELLED)
}

/// Neither a check nor a test nor a worker's word verifies code that has not run.
fn not_shown_to_run(gap: &crate::session::candidate::RuntimeGap) -> ToolFailure {
    let message = super::super::refusal(SET_AGENT_GATE_TOOL, format_args!("not recorded. {}", gap.record()));
    let mut failure = ToolFailure::no_effects(ToolFailureCode::InvalidInput, message);
    failure.safe_next_actions.push(RUN_BEFORE_VERDICT.to_owned());
    failure
}
/// Whether any row failed, and the strongest effect the rows can have had.
struct Settled {
    failed: bool,
    effects: ToolEffectsState,
}

impl Default for Settled {
    fn default() -> Self {
        Self { failed: false, effects: ToolEffectsState::None }
    }
}

impl Settled {
    fn add(&mut self, row: Result<(), &ToolFailure>) {
        self.failed |= row.is_err();
        let effects = row.map_or_else(|failure| failure.effects, |()| ToolEffectsState::Reported);
        self.effects = match (self.effects, effects) {
            (ToolEffectsState::Unknown, _) | (_, ToolEffectsState::Unknown) => ToolEffectsState::Unknown,
            (ToolEffectsState::Reported, _) | (_, ToolEffectsState::Reported) => ToolEffectsState::Reported,
            (ToolEffectsState::None, ToolEffectsState::None) => ToolEffectsState::None,
        };
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetAgentGateArgs {
    attempts: Vec<AttemptArgs>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AttemptArgs {
    assignment_id: String,
    expected_attempt_id: String,
    verdicts: Vec<Verdict>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Verdict {
    gate: GateKind,
    status: GateStatus,
    reason: String,
}

struct AttemptVerdicts {
    assignment_id: AssignmentId,
    expected_attempt_id: AttemptId,
    verdicts: Vec<Verdict>,
}

impl SetAgentGateArgs {
    fn checked(self) -> Result<Vec<AttemptVerdicts>, FunctionCallError> {
        let refused = || argument_refusal(VERDICT_ARGUMENTS, "set_agent_gate");
        if !(1..=MAX_VERDICT_ATTEMPTS).contains(&self.attempts.len()) {
            return Err(refused());
        }
        let mut assignments = BTreeSet::new();
        self.attempts
            .into_iter()
            .map(|AttemptArgs { assignment_id, expected_attempt_id, verdicts }| {
                let assignment_id = parse_assignment_id(SET_AGENT_GATE_TOOL, &assignment_id)?;
                let expected_attempt_id = AttemptId::parse(&expected_attempt_id)
                    .map_err(|error| task_store_error(SET_AGENT_GATE_TOOL, error))?;
                let mut gates = BTreeSet::new();
                let distinct = verdicts
                    .iter()
                    .all(|verdict| VERDICT_STATUSES.contains(&verdict.status) && gates.insert(verdict.gate));
                if verdicts.is_empty() || !distinct || !assignments.insert(assignment_id.to_string()) {
                    return Err(refused());
                }
                Ok(AttemptVerdicts { assignment_id, expected_attempt_id, verdicts })
            })
            .collect()
    }
}

#[derive(Serialize)]
struct AttemptRow {
    assignment_id: AssignmentId,
    expected_attempt_id: AttemptId,
    #[serde(flatten)]
    outcome: AttemptOutcome,
}

#[derive(Serialize)]
#[serde(untagged)]
enum AttemptOutcome {
    Evaluated {
        results: Vec<VerdictRow>,
        #[serde(skip_serializing_if = "Option::is_none")]
        attempt: Option<AttemptStanding>,
    },
    Refused {
        tool_failure: Box<ToolFailure>,
    },
}

#[derive(Serialize)]
struct VerdictRow {
    gate: GateKind,
    #[serde(flatten)]
    outcome: VerdictOutcome,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum VerdictOutcome {
    Recorded(GateStatus),
    ToolFailure(Box<ToolFailure>),
}
