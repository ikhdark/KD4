//! Owns one ordered batch of explicit gate verdicts on an exact sealed attempt.

use std::collections::BTreeSet;

use codex_protocol::tool_failure::ToolEffectsState;
use codex_tools::JsonToolOutput;

use super::*;

pub(in super::super) const MAX_BATCH_VERDICTS: usize = GateKind::ALL.len();

pub(in super::super) fn is_batch_status(status: GateStatus) -> bool {
    status.is_sealed() && status != GateStatus::Waived
}

const BATCH_ITEMS: &str =
    "Supply one verdict object per distinct gate, with a sealed, non-waiver status.";
const BATCH_FAILED: &str = "Inspect results in input order. Reconcile uncertain rows against the task. Never replay recorded verdicts.";
const BATCH_CANCELLED: &str = "Gate batch was cancelled before this verdict started.";

pub(super) async fn handle_batch(
    invocation: &ToolInvocation,
    input: &JsonValue,
) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    if !input["verdicts"].as_array().is_some_and(|rows| {
        (1..=MAX_BATCH_VERDICTS).contains(&rows.len()) && rows.iter().all(JsonValue::is_object)
    }) {
        return Err(argument_refusal(BATCH_ITEMS, "set_agent_gate_batch"));
    }
    let args: BatchArgs = crate::tools::handlers::deserialize_argument_value(input)?;
    let mut kinds = BTreeSet::new();
    if !args
        .verdicts
        .iter()
        .all(|verdict| is_batch_status(verdict.status) && kinds.insert(verdict.gate))
    {
        return Err(argument_refusal(BATCH_ITEMS, "set_agent_gate_batch"));
    }
    let assignment_id = parse_assignment_id(SET_AGENT_GATE_TOOL, &args.assignment_id)?;
    let attempt_id = AttemptId::parse(&args.expected_attempt_id)
        .map_err(|error| task_store_error(SET_AGENT_GATE_TOOL, error))?;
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

    let telemetry = &invocation.step_context.turn.session_telemetry;
    let mut results = Vec::with_capacity(args.verdicts.len());
    for verdict in args.verdicts {
        let result = if invocation.cancellation_token.is_cancelled() {
            Err(ToolFailure::no_effects(
                ToolFailureCode::Cancelled,
                BATCH_CANCELLED,
            ))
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
            Ok(gate) => {
                coordinator
                    .maybe_emit_terminal_metrics(assignment_id, telemetry)
                    .await;
                Outcome::Recorded { gate }
            }
            Err(tool_failure) => Outcome::Failed {
                gate: verdict.gate,
                tool_failure: Box::new(tool_failure),
            },
        });
    }

    let mut effects = ToolEffectsState::None;
    let mut success = true;
    for result in &results {
        match result {
            Outcome::Recorded { .. } if effects != ToolEffectsState::Unknown => {
                effects = ToolEffectsState::Reported;
            }
            Outcome::Recorded { .. } => {}
            Outcome::Failed { tool_failure, .. } => {
                success = false;
                effects = match (effects, tool_failure.effects) {
                    (ToolEffectsState::Unknown, _) | (_, ToolEffectsState::Unknown) => {
                        ToolEffectsState::Unknown
                    }
                    (ToolEffectsState::Reported, _) | (_, ToolEffectsState::Reported) => {
                        ToolEffectsState::Reported
                    }
                    (ToolEffectsState::None, ToolEffectsState::None) => ToolEffectsState::None,
                };
            }
        }
    }
    let mut output = serde_json::json!({ "results": results });
    if !success {
        let mut failure =
            ToolFailure::new(ToolFailureCode::Failed, BATCH_FAILED).with_completed_execution();
        failure.effects = effects;
        output["tool_failure"] = serde_json::json!(failure);
    }
    Ok(boxed_tool_output(JsonToolOutput::with_success(
        output,
        Some(success),
    )))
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
