//! Owns the root's decisions on a task's gates.

use std::sync::Arc;

use codex_agent_task_store::AgentGate;
use codex_agent_task_store::AttemptId;
use codex_agent_task_store::GateKind;
use codex_agent_task_store::GateStatus;

use super::SET_AGENT_GATE_TOOL;
use super::WAIVE_AGENT_GATE_TOOL;
use super::parse_assignment_id;
use super::require_typed_store;
use super::super::*;
use super::task_store_error;

pub(super) async fn handle_set_agent_gate(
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
        .map_err(|error| task_store_error(SET_AGENT_GATE_TOOL, error))?;
    coordinator
        .maybe_emit_terminal_metrics(assignment_id, &turn.session_telemetry)
        .await;
    Ok(boxed_tool_output(SetAgentGateResult { gate }))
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
        .map_err(|error| task_store_error(WAIVE_AGENT_GATE_TOOL, error))?;
    coordinator
        .maybe_emit_terminal_metrics(assignment_id, &turn.session_telemetry)
        .await;
    Ok(boxed_tool_output(WaiveAgentGateResult { gate }))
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
}

#[derive(Debug, Serialize)]
struct WaiveAgentGateResult {
    gate: AgentGate,
}

impl_json_output!(SetAgentGateResult, SET_AGENT_GATE_TOOL);

impl_json_output!(WaiveAgentGateResult, WAIVE_AGENT_GATE_TOOL);
