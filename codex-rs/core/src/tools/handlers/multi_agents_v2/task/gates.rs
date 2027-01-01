//! Owns the root's gate operations: the waiver, and the refusals it shares with the verdicts.

use std::sync::Arc;

use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AttemptId;
use codex_agent_task_store::GateKind;
use codex_agent_task_store::GateStatus;
use codex_agent_task_store::StoreError;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use serde_json::json;

use super::SET_AGENT_GATE_TOOL;
use super::WAIVE_AGENT_GATE_TOOL;
use super::parse_assignment_id;
use super::require_typed_store;
use super::super::*;
use super::task_store_error;

mod standing;
mod verdicts;

pub(super) use verdicts::MAX_ATTEMPT_VERDICTS;
pub(super) use verdicts::MAX_VERDICT_ATTEMPTS;
pub(super) use verdicts::VERDICT_STATUSES;
pub(super) use verdicts::handle_set_agent_gate;
use standing::AttemptStanding;

const WRONG_GATE_ATTEMPT: &str = "requested attempt is not the current attempt";
const UNSEALED_GATE_ATTEMPT: &str = "requested attempt is current, but its worker has not sealed a receipt";
const NO_GATE_RETARGET: &str =
    "Do not give this verdict to a newer attempt that you have not evaluated, and do not repeat a recorded verdict.";
const AWAIT_SEALED_RECEIPT: &str = concat!(
    "Wait for its receipt with agent_team/wait, then evaluate it and record the verdict.",
);

enum GateAttemptRefusal {
    Wrong { observed_current: Option<AttemptId> },
    Unsealed,
}

fn gate_attempt_refusal(
    tool: &str,
    assignment_id: AssignmentId,
    expected_attempt_id: AttemptId,
    refusal: GateAttemptRefusal,
) -> FunctionCallError {
    let (code, reason, observed_current, action) = match refusal {
        GateAttemptRefusal::Wrong { observed_current } => (
            ToolFailureCode::StaleInput, WRONG_GATE_ATTEMPT, observed_current,
            format!(
                "details.current_attempt is how the assignment stands now. {NO_GATE_RETARGET}"
            ),
        ),
        // Not a blocked operation, which would end the root's turn: the receipt can still come.
        GateAttemptRefusal::Unsealed => (
            ToolFailureCode::Failed, UNSEALED_GATE_ATTEMPT, Some(expected_attempt_id),
            AWAIT_SEALED_RECEIPT.into(),
        ),
    };
    let mut failure = ToolFailure::no_effects(
        code,
        super::refusal(tool, format_args!("assignment_id={assignment_id}, expected_attempt_id={expected_attempt_id}: {reason}.")),
    );
    failure.safe_next_actions.push(action);
    failure.details = Some(json!({
        "assignment_id": assignment_id,
        "expected_attempt_id": expected_attempt_id,
        "observed_current_attempt_id": observed_current,
        "current_task_recovery": super::lookup::task_recovery(assignment_id, None),
    }));
    FunctionCallError::structured(failure)
}

/// Adds how the assignment stands now, so that the caller need not read it first.
pub(in crate::tools::handlers::multi_agents_v2) async fn with_current_attempt(
    session: &crate::session::session::Session,
    telemetry: &codex_otel::SessionTelemetry,
    assignment_id: AssignmentId,
    mut failure: ToolFailure,
) -> ToolFailure {
    let coordinator = session.services.agent_control.task_coordinator();
    if let Some(standing) = AttemptStanding::read(coordinator, assignment_id, telemetry).await
        && let Some(details) = failure.details.as_mut()
    {
        details["current_attempt"] = json!(standing);
    }
    failure
}

fn gate_write_error(
    tool: &'static str,
    assignment_id: AssignmentId,
    expected_attempt_id: AttemptId,
    error: StoreError,
) -> FunctionCallError {
    // The store refuses all but the last before it commits anything.
    let refusal = match error {
        StoreError::AttemptNotActive(attempt_id) if attempt_id == expected_attempt_id => {
            GateAttemptRefusal::Wrong { observed_current: None }
        }
        StoreError::AttemptNotSealed(_) => GateAttemptRefusal::Unsealed,
        StoreError::GateAlreadySealed { .. }
        | StoreError::GateNotPending { .. }
        | StoreError::InvalidAssignment(_) => return argument_refusal(super::refusal(tool, error), "agent_gate"),
        error => return task_store_error(tool, error),
    };
    gate_attempt_refusal(tool, assignment_id, expected_attempt_id, refusal)
}

pub(super) async fn handle_waive_agent_gate(
    invocation: ToolInvocation,
) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    let ToolInvocation {
        session,
        step_context,
        payload,
        ..
    } = invocation;
    let turn = Arc::clone(&step_context.turn);
    let arguments = function_arguments(payload)?;
    let args: WaiveAgentGateArgs = parse_arguments(&arguments)?;
    let assignment_id = parse_assignment_id(WAIVE_AGENT_GATE_TOOL, &args.assignment_id)?;
    let expected_attempt_id = AttemptId::parse(&args.expected_attempt_id)
        .map_err(|error| task_store_error(WAIVE_AGENT_GATE_TOOL, error))?;
    let coordinator = session.services.agent_control.task_coordinator();
    let store = require_typed_store(coordinator, WAIVE_AGENT_GATE_TOOL)?;
    let gate = store
        .waive_agent_gate(
            coordinator
                .root_actor()
                .map_err(|error| task_store_error(WAIVE_AGENT_GATE_TOOL, error))?,
            assignment_id,
            expected_attempt_id,
            args.gate,
            args.reason,
        )
        .await;
    let gate = match gate {
        Ok(gate) => gate,
        Err(error) => {
            let failure = gate_write_error(WAIVE_AGENT_GATE_TOOL, assignment_id, expected_attempt_id, error).failure();
            return Err(FunctionCallError::structured(
                with_current_attempt(&session, &turn.session_telemetry, assignment_id, failure).await,
            ));
        }
    };
    let attempt = AttemptStanding::read(coordinator, assignment_id, &turn.session_telemetry).await;
    Ok(boxed_tool_output(WaiveAgentGateResult { gate: gate.kind, recorded: gate.status, attempt }))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WaiveAgentGateArgs {
    assignment_id: String,
    expected_attempt_id: String,
    gate: GateKind,
    reason: String,
}

#[derive(Debug, Serialize)]
struct WaiveAgentGateResult {
    gate: GateKind,
    recorded: GateStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    attempt: Option<AttemptStanding>,
}

impl_json_output!(WaiveAgentGateResult, WAIVE_AGENT_GATE_TOOL);
