//! Owns the root's decisions on a task's gates.

use std::sync::Arc;

use codex_agent_task_store::AgentGate;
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

mod batch;
mod standing;

pub(super) use batch::MAX_BATCH_ATTEMPTS;
pub(super) use batch::MAX_BATCH_VERDICTS;
pub(super) use batch::is_batch_status;
use standing::AttemptStanding;

const WRONG_GATE_ATTEMPT: &str = "requested attempt is not the current attempt";
const UNSEALED_GATE_ATTEMPT: &str = "requested attempt is current but not sealed; this batch requires a seal";
const NO_GATE_RETARGET: &str = "Do not substitute a newer attempt or replay a recorded verdict.";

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
    let (code, reason, observed_current) = match refusal {
        GateAttemptRefusal::Wrong { observed_current } => (
            ToolFailureCode::StaleInput, WRONG_GATE_ATTEMPT, observed_current,
        ),
        GateAttemptRefusal::Unsealed => (
            ToolFailureCode::RequiredOperationBlocked, UNSEALED_GATE_ATTEMPT, Some(expected_attempt_id),
        ),
    };
    let action = format!(
        "Use agent_task/get with assignment_id={assignment_id} and omit attempt_id to read current_attempt, receipt and gates. {NO_GATE_RETARGET}"
    );
    let mut failure = ToolFailure::no_effects(
        code,
        format!("{tool}: assignment_id={assignment_id}, expected_attempt_id={expected_attempt_id}: {reason}."),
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

fn gate_write_error(
    tool: &'static str,
    assignment_id: AssignmentId,
    expected_attempt_id: AttemptId,
    error: StoreError,
) -> FunctionCallError {
    match error {
        StoreError::AttemptNotActive(attempt_id) if attempt_id == expected_attempt_id => {
            gate_attempt_refusal(
                tool,
                assignment_id,
                expected_attempt_id,
                GateAttemptRefusal::Wrong { observed_current: None },
            )
        }
        error => task_store_error(tool, error),
    }
}

pub(super) async fn handle_set_agent_gate(
    invocation: ToolInvocation,
) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    if let Some(parsed) =
        crate::tools::handlers::ParsedFunctionArguments::from_payload(&invocation.payload)
        && let Ok(input) = parsed.checked_value()
    {
        if input.get("attempts").is_some() {
            return batch::handle_attempts(&invocation, input).await;
        }
        if input.get("verdicts").is_some() {
            return batch::handle_batch(&invocation, input).await;
        }
    }
    let ToolInvocation {
        session,
        step_context,
        payload,
        ..
    } = invocation;
    let turn = Arc::clone(&step_context.turn);
    let arguments = function_arguments(payload)?;
    let args: SetAgentGateArgs = parse_arguments(&arguments)?;
    let assignment_id = parse_assignment_id(SET_AGENT_GATE_TOOL, &args.assignment_id)?;
    let expected_attempt_id = args
        .expected_attempt_id
        .parse::<AttemptId>()
        .map_err(|error| task_store_error(SET_AGENT_GATE_TOOL, error))?;
    let coordinator = session.services.agent_control.task_coordinator();
    let actor = coordinator
        .root_actor()
        .map_err(|error| task_store_error(SET_AGENT_GATE_TOOL, error))?;
    let store = require_typed_store(coordinator, SET_AGENT_GATE_TOOL)?;
    let gate = store
        .set_agent_gate(
            actor,
            assignment_id,
            expected_attempt_id,
            args.gate,
            args.status,
            args.reason,
        )
        .await
        .map_err(|error| gate_write_error(SET_AGENT_GATE_TOOL, assignment_id, expected_attempt_id, error))?;
    let attempt = AttemptStanding::read(coordinator, assignment_id, &turn.session_telemetry).await;
    Ok(boxed_tool_output(SetAgentGateResult { gate, attempt }))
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
            args.gate.into(),
            args.reason,
        )
        .await
        .map_err(|error| gate_write_error(WAIVE_AGENT_GATE_TOOL, assignment_id, expected_attempt_id, error))?;
    let attempt = AttemptStanding::read(coordinator, assignment_id, &turn.session_telemetry).await;
    Ok(boxed_tool_output(WaiveAgentGateResult { gate, attempt }))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SetAgentGateArgs {
    assignment_id: String,
    expected_attempt_id: String,
    gate: GateKind,
    status: GateStatus,
    reason: String,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WaivableGateKind {
    Review,
    Verification,
}

impl From<WaivableGateKind> for GateKind {
    fn from(value: WaivableGateKind) -> Self {
        match value {
            WaivableGateKind::Review => Self::Review,
            WaivableGateKind::Verification => Self::Verification,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WaiveAgentGateArgs {
    assignment_id: String,
    expected_attempt_id: String,
    gate: WaivableGateKind,
    reason: String,
}

#[derive(Debug, Serialize)]
struct SetAgentGateResult {
    gate: AgentGate,
    #[serde(skip_serializing_if = "Option::is_none")]
    attempt: Option<AttemptStanding>,
}

#[derive(Debug, Serialize)]
struct WaiveAgentGateResult {
    gate: AgentGate,
    #[serde(skip_serializing_if = "Option::is_none")]
    attempt: Option<AttemptStanding>,
}

impl_json_output!(SetAgentGateResult, SET_AGENT_GATE_TOOL);

impl_json_output!(WaiveAgentGateResult, WAIVE_AGENT_GATE_TOOL);
