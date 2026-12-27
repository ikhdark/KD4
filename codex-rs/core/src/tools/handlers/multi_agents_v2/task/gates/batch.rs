//! Owns ordered batches of explicit gate verdicts on exact sealed attempts.

use std::collections::BTreeSet;

use codex_protocol::tool_failure::ToolEffectsState;
use codex_tools::JsonToolOutput;

use super::*;

pub(in super::super) const MAX_BATCH_VERDICTS: usize = GateKind::ALL.len();
pub(in super::super) const MAX_BATCH_ATTEMPTS: usize = 16;

pub(in super::super) fn is_batch_status(status: GateStatus) -> bool {
    status.is_sealed() && status != GateStatus::Waived
}

const BATCH_ITEMS: &str =
    "Supply one verdict object per distinct gate, with a sealed, non-waiver status.";
const ATTEMPT_ITEMS: &str = "Supply 1-16 attempts, one per assignment, each with assignment_id, expected_attempt_id and one or more verdicts.";
const _: () = assert!(MAX_BATCH_ATTEMPTS == 16);
const BATCH_FAILED: &str = "Inspect results in input order. Reconcile uncertain rows against the task. Never replay recorded verdicts.";
const BATCH_CANCELLED: &str = "Gate batch was cancelled before this verdict started.";

/// Verdicts for one attempt: `assignment_id`, `expected_attempt_id` and `verdicts`.
pub(super) async fn handle_batch(
    invocation: &ToolInvocation,
    input: &JsonValue,
) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    if !has_verdict_rows(input) {
        return Err(argument_refusal(BATCH_ITEMS, "set_agent_gate_batch"));
    }
    let args: BatchArgs = crate::tools::handlers::deserialize_argument_value(input)?;
    let record = record_attempt(invocation, args.checked()?).await?;
    let settled = Settled::of(&record.results);
    Ok(batch_output(serde_json::json!(record), settled))
}

/// Verdicts for several attempts. Every row is checked before the first verdict is recorded.
/// A stale or unsealed attempt then fails its own row only.
pub(super) async fn handle_attempts(
    invocation: &ToolInvocation,
    input: &JsonValue,
) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    if !input["attempts"].as_array().is_some_and(|rows| {
        (1..=MAX_BATCH_ATTEMPTS).contains(&rows.len()) && rows.iter().all(has_verdict_rows)
    }) {
        return Err(argument_refusal(ATTEMPT_ITEMS, "set_agent_gate_batch"));
    }
    let args: AttemptsArgs = crate::tools::handlers::deserialize_argument_value(input)?;
    let mut assignments = BTreeSet::new();
    let mut attempts = Vec::with_capacity(args.attempts.len());
    for attempt in args.attempts {
        let attempt = attempt.checked()?;
        if !assignments.insert(attempt.assignment_id.to_string()) {
            return Err(argument_refusal(ATTEMPT_ITEMS, "set_agent_gate_batch"));
        }
        attempts.push(attempt);
    }
    let mut settled = Settled::default();
    let mut rows = Vec::with_capacity(attempts.len());
    for attempt in attempts {
        let (assignment_id, expected_attempt_id) = (attempt.assignment_id, attempt.attempt_id);
        let outcome = match record_attempt(invocation, attempt).await {
            Ok(record) => {
                settled.add(Settled::of(&record.results));
                AttemptOutcome::Evaluated(record)
            }
            Err(error) => {
                // An attempt is refused only before its first verdict is written.
                let mut tool_failure = Box::new(error.failure());
                tool_failure.effects = ToolEffectsState::None;
                settled.add(Settled { failed: true, effects: tool_failure.effects });
                AttemptOutcome::Refused { tool_failure }
            }
        };
        rows.push(AttemptRow { assignment_id, expected_attempt_id, outcome });
    }
    Ok(batch_output(serde_json::json!({ "attempts": rows }), settled))
}

fn has_verdict_rows(input: &JsonValue) -> bool {
    input["verdicts"].as_array().is_some_and(|rows| {
        (1..=MAX_BATCH_VERDICTS).contains(&rows.len()) && rows.iter().all(JsonValue::is_object)
    })
}

async fn record_attempt(
    invocation: &ToolInvocation,
    CheckedAttempt { assignment_id, attempt_id, verdicts }: CheckedAttempt,
) -> Result<AttemptRecord, FunctionCallError> {
    if invocation.cancellation_token.is_cancelled() {
        return Err(FunctionCallError::structured(cancelled()));
    }
    let coordinator = invocation.session.services.agent_control.task_coordinator();
    let actor = coordinator
        .root_actor()
        .map_err(|error| task_store_error(SET_AGENT_GATE_TOOL, error))?;
    let store = require_typed_store(coordinator, SET_AGENT_GATE_TOOL)?;
    let current = coordinator
        .get_agent_task_authorization(assignment_id)
        .await
        .map_err(|error| task_store_error(SET_AGENT_GATE_TOOL, error))?
        .current_attempt;
    let refusal = if current.attempt_id != attempt_id {
        Some(GateAttemptRefusal::Wrong { observed_current: Some(current.attempt_id) })
    } else if current.sealed_at.is_none() {
        Some(GateAttemptRefusal::Unsealed)
    } else {
        None
    };
    if let Some(refusal) = refusal {
        return Err(gate_attempt_refusal(SET_AGENT_GATE_TOOL, assignment_id, attempt_id, refusal));
    }

    let mut results = Vec::with_capacity(verdicts.len());
    for verdict in verdicts {
        let result = if invocation.cancellation_token.is_cancelled() {
            Err(cancelled())
        } else {
            // The owner still fences every write, including a correction between rows.
            store
                .set_agent_gate(
                    actor.clone(),
                    assignment_id,
                    attempt_id,
                    verdict.gate,
                    verdict.status,
                    verdict.reason,
                )
                .await
                .map_err(|error| gate_write_error(SET_AGENT_GATE_TOOL, assignment_id, attempt_id, error).failure())
        };
        results.push(match result {
            Ok(gate) => Outcome::Recorded { gate },
            Err(tool_failure) => Outcome::Failed {
                gate: verdict.gate,
                tool_failure: Box::new(tool_failure),
            },
        });
    }
    let telemetry = &invocation.step_context.turn.session_telemetry;
    let attempt = AttemptStanding::read(coordinator, assignment_id, telemetry).await;
    Ok(AttemptRecord { results, attempt })
}

fn cancelled() -> ToolFailure {
    ToolFailure::no_effects(ToolFailureCode::Cancelled, BATCH_CANCELLED)
}

/// Whether any row failed, and the strongest effect the rows can have had.
#[derive(Clone, Copy)]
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
    fn of(results: &[Outcome]) -> Self {
        let mut settled = Self::default();
        for result in results {
            settled.add(match result {
                Outcome::Recorded { .. } => Self { failed: false, effects: ToolEffectsState::Reported },
                Outcome::Failed { tool_failure, .. } => Self { failed: true, effects: tool_failure.effects },
            });
        }
        settled
    }

    fn add(&mut self, other: Self) {
        self.failed |= other.failed;
        self.effects = match (self.effects, other.effects) {
            (ToolEffectsState::Unknown, _) | (_, ToolEffectsState::Unknown) => ToolEffectsState::Unknown,
            (ToolEffectsState::Reported, _) | (_, ToolEffectsState::Reported) => ToolEffectsState::Reported,
            (ToolEffectsState::None, ToolEffectsState::None) => ToolEffectsState::None,
        };
    }
}

fn batch_output(mut output: JsonValue, settled: Settled) -> Box<dyn ToolOutput> {
    if settled.failed {
        let mut failure =
            ToolFailure::new(ToolFailureCode::Failed, BATCH_FAILED).with_completed_execution();
        failure.effects = settled.effects;
        output["tool_failure"] = serde_json::json!(failure);
    }
    boxed_tool_output(JsonToolOutput::with_success(output, Some(!settled.failed)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AttemptsArgs {
    attempts: Vec<BatchArgs>,
}

struct CheckedAttempt {
    assignment_id: AssignmentId,
    attempt_id: AttemptId,
    verdicts: Vec<Verdict>,
}

impl BatchArgs {
    fn checked(self) -> Result<CheckedAttempt, FunctionCallError> {
        let mut kinds = BTreeSet::new();
        if !self
            .verdicts
            .iter()
            .all(|verdict| is_batch_status(verdict.status) && kinds.insert(verdict.gate))
        {
            return Err(argument_refusal(BATCH_ITEMS, "set_agent_gate_batch"));
        }
        Ok(CheckedAttempt {
            assignment_id: parse_assignment_id(SET_AGENT_GATE_TOOL, &self.assignment_id)?,
            attempt_id: AttemptId::parse(&self.expected_attempt_id)
                .map_err(|error| task_store_error(SET_AGENT_GATE_TOOL, error))?,
            verdicts: self.verdicts,
        })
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
    Evaluated(AttemptRecord),
    Refused { tool_failure: Box<ToolFailure> },
}

#[derive(Serialize)]
struct AttemptRecord {
    results: Vec<Outcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    attempt: Option<AttemptStanding>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BatchArgs {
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

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Outcome {
    Recorded {
        gate: AgentGate,
    },
    Failed {
        gate: GateKind,
        tool_failure: Box<ToolFailure>,
    },
}
