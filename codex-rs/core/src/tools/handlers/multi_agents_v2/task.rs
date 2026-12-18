use super::*;
use crate::agent::task_capabilities::ColdReviewContext;
use codex_agent_task_store::AcceptanceCriterion;
use codex_agent_task_store::AgentGate;
use codex_agent_task_store::AgentReceipt;
use codex_agent_task_store::AssignmentKind;
use codex_agent_task_store::AgentTask;
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::Attempt;
use codex_agent_task_store::AttemptAmendment;
use codex_agent_task_store::AttemptId;
use codex_agent_task_store::DEFAULT_OBSERVATION_LIMIT;
use codex_agent_task_store::GateKind;
use codex_agent_task_store::GateStatus;
use codex_agent_task_store::MAX_OBSERVATION_LIMIT;
use codex_agent_task_store::StoreError;
use codex_agent_task_store::ValidationCall;
use codex_protocol::ThreadId;
use codex_tools::JsonSchema;
use codex_tools::ToolSpec;
use serde_json::json;
use std::collections::BTreeSet;
use std::sync::Arc;

mod evaluation;
mod projection;
mod receipt;
mod spec;

use evaluation::build_evaluation_context;
use projection::bounded_receipt_projection;
use projection::receipt_projection_json_pointers;
use projection::task_projection;
use projection::task_projection_json_pointers;
use receipt::handle_submit_agent_receipt;
use spec::abandon_agent_task_spec;
use spec::amend_agent_task_spec;
use spec::assignment_id_schema;
use spec::function_spec;
use spec::get_agent_task_spec;
use spec::object_schema;
use spec::set_agent_gate_spec;
use spec::string_array_schema;
use spec::submit_agent_receipt_spec;
use spec::waive_agent_gate_spec;

const GET_AGENT_TASK_TOOL: &str = "get_agent_task";
const SUBMIT_AGENT_RECEIPT_TOOL: &str = "submit_agent_receipt";
const SET_AGENT_GATE_TOOL: &str = "set_agent_gate";
const AMEND_AGENT_TASK_TOOL: &str = "amend_agent_task";
const WAIVE_AGENT_GATE_TOOL: &str = "waive_agent_gate";
const ABANDON_AGENT_TASK_TOOL: &str = "abandon_agent_task";

pub(crate) struct GetAgentTaskHandler;
pub(crate) use partial_result::GetAgentPartialResultHandler;
pub(crate) use partial_result::GroupAgentFindingsHandler;
pub(crate) use partial_result::PublishAgentPartialResultHandler;
pub(crate) struct SubmitAgentReceiptHandler;
pub(crate) struct SetAgentGateHandler;
pub(crate) struct AmendAgentTaskHandler;
pub(crate) struct WaiveAgentGateHandler;
pub(crate) struct AbandonAgentTaskHandler;

macro_rules! define_handler {
    ($handler:ident, $tool_name:expr, $spec:ident, $handle:ident, $parallel:expr) => {
        impl ToolExecutor<ToolInvocation> for $handler {
            fn tool_name(&self) -> ToolName {
                ToolName::plain($tool_name)
            }

            fn spec(&self) -> ToolSpec {
                $spec()
            }

            fn supports_parallel_tool_calls(&self) -> bool {
                $parallel
            }

            fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
                Box::pin($handle(invocation))
            }
        }

        impl CoreToolRuntime for $handler {
            fn matches_kind(&self, payload: &ToolPayload) -> bool {
                matches!(payload, ToolPayload::Function { .. })
            }
        }
    };
}

define_handler!(
    GetAgentTaskHandler,
    GET_AGENT_TASK_TOOL,
    get_agent_task_spec,
    handle_get_agent_task,
    true
);
define_handler!(
    SubmitAgentReceiptHandler,
    SUBMIT_AGENT_RECEIPT_TOOL,
    submit_agent_receipt_spec,
    handle_submit_agent_receipt,
    false
);
define_handler!(
    SetAgentGateHandler,
    SET_AGENT_GATE_TOOL,
    set_agent_gate_spec,
    handle_set_agent_gate,
    false
);
define_handler!(
    AmendAgentTaskHandler,
    AMEND_AGENT_TASK_TOOL,
    amend_agent_task_spec,
    handle_amend_agent_task,
    false
);
define_handler!(
    WaiveAgentGateHandler,
    WAIVE_AGENT_GATE_TOOL,
    waive_agent_gate_spec,
    handle_waive_agent_gate,
    false
);
define_handler!(
    AbandonAgentTaskHandler,
    ABANDON_AGENT_TASK_TOOL,
    abandon_agent_task_spec,
    handle_abandon_agent_task,
    false
);

async fn load_authorized_task(
    coordinator: &crate::agent::task_coordinator::AgentTaskCoordinator,
    _turn: &crate::session::turn_context::TurnContext,
    assignment_id: AssignmentId,
    observation_limit: usize,
    tool_name: &'static str,
) -> Result<AgentTask, FunctionCallError> {
    coordinator
        .get_agent_task(assignment_id, Some(observation_limit))
        .await
        .map_err(|error| task_store_error(tool_name, error))
}

async fn handle_get_agent_task(
    invocation: ToolInvocation,
) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    let ToolInvocation {
        session,
        step_context,
        payload,
        call_id,
        ..
    } = invocation;
    let turn = Arc::clone(&step_context.turn);
    let arguments = function_arguments(payload)?;
    let args: GetAgentTaskArgs = parse_arguments(&arguments)?;
    let assignment_id = parse_assignment_id(GET_AGENT_TASK_TOOL, &args.assignment_id)?;
    let observation_limit = args
        .observation_limit
        .unwrap_or(DEFAULT_OBSERVATION_LIMIT)
        .min(MAX_OBSERVATION_LIMIT);

    let coordinator = session.services.agent_control.task_coordinator();
    let caller_binding = coordinator.binding_for_turn(&turn);
    if let Some(attempt_id) = args.attempt_id {
        let attempt_id = AttemptId::parse(&attempt_id)
            .map_err(|error| task_store_error(GET_AGENT_TASK_TOOL, error))?;
        coordinator.get_agent_task_authorization(assignment_id).await
            .map_err(|error| task_store_error(GET_AGENT_TASK_TOOL, error))?;
        let store = coordinator.store().ok_or_else(|| FunctionCallError::RespondToModel(
            "get_agent_task: task store is unavailable".into()))?;
        let (attempt, receipt) = store.get_agent_attempt(assignment_id, attempt_id).await
            .map_err(|error| match error {
                StoreError::InvalidAssignment(_) => FunctionCallError::structured(
                    codex_protocol::tool_failure::ToolFailure::handler_refusal(
                        codex_protocol::tool_failure::ToolFailureCode::InvalidInput,
                        format!("{GET_AGENT_TASK_TOOL}: {error}"),
                        "get_agent_task_lookup",
                    ),
                ),
                error => task_store_error(GET_AGENT_TASK_TOOL, error),
            })?;
        return Ok(boxed_tool_output(AgentAttemptResult { attempt, receipt, acceptance: "not_evaluated" }));
    }
    let task = load_authorized_task(
        coordinator, &turn, assignment_id, observation_limit, GET_AGENT_TASK_TOOL,
    ).await?;
    let (cold_review_context, receipt_handoffs) = if caller_binding
        .as_ref()
        .is_some_and(|binding| binding.assignment_id == assignment_id)
    {
        build_evaluation_context(session.as_ref(), turn.config.cwd.as_path(), &task).await?
    } else {
        (None, Vec::new())
    };
    if let Some(binding) = &caller_binding
        && !receipt_handoffs.is_empty()
    {
        // Handoff acquisition can span several reads. Do not publish it for a
        // turn whose assignment was rebound to a correction in the meantime.
        let store = coordinator.store().ok_or_else(|| {
            FunctionCallError::RespondToModel(format!(
                "{GET_AGENT_TASK_TOOL}: the typed task store is unavailable"
            ))
        })?;
        let authorization = store
            .get_agent_task_authorization(binding.assignment_id)
            .await
            .map_err(|error| task_store_error(GET_AGENT_TASK_TOOL, error))?;
        if authorization.root_session_id != binding.root_session_id
            || authorization.current_attempt.attempt_id != binding.attempt_id
        {
            return Err(FunctionCallError::RespondToModel(format!(
                "{GET_AGENT_TASK_TOOL}: receipt handoff requires the caller's current bound attempt"
            )));
        }
    }
    coordinator
        .emit_terminal_metrics_from_snapshot(&task, &turn.session_telemetry);
    let mut result = GetAgentTaskResult {
        task,
        cold_review_context,
        receipt_handoffs,
        handoff_recovery: None,
        bootstrap_recovery: None,
    };
    if !result.receipt_handoffs.is_empty() {
        let full = serde_json::to_value(&result).map_err(|error| {
            FunctionCallError::RespondToModel(format!("{GET_AGENT_TASK_TOOL}: cannot serialize evidence handoff: {error}"))
        })?;
        let canonical = codex_tools::CanonicalToolResult::json(full);
        // Optional evidence uses the ordinary snapshot owner. Requiring generic
        // canonical delivery would oblige Code Mode to read the entire handoff.
        let artifact = crate::tools::command_output_artifact::create_canonical_output_artifact(
            &turn.config.codex_home, &session.thread_id.to_string(), &canonical,
        ).await;
        let artifact_id = artifact.artifact_id().filter(|_| {
            artifact.complete && artifact.retained_bytes == canonical.exact_bytes
                && artifact.unavailable_ranges.is_empty()
        }).ok_or_else(|| FunctionCallError::RespondToModel(format!(
            "{GET_AGENT_TASK_TOOL}: complete evidence handoff could not be retained; retry this read"
        )))?;
        session.register_tool_artifact_origin(
            artifact_id.clone(), call_id, canonical.exact_bytes, canonical.sha256.clone(),
        ).await;
        result.handoff_recovery = Some(json!({
            "artifact_id": artifact_id,
            "canonical_sha256": canonical.sha256,
            "canonical_bytes": canonical.exact_bytes,
            "tool": "read_tool_output",
            "selector_kind": "json_pointer",
        }));
    } else if caller_binding
        .as_ref()
        .is_some_and(|binding| binding.assignment_id == assignment_id)
        && let Some(capsule) = result.task.assignment.task_capsule.as_ref()
    {
        // The current contract and attempt are already returned in structured
        // fields. Keep the original bootstrap available without resending its
        // contract as an escaped JSON string on every worker lookup.
        let canonical = codex_tools::CanonicalToolResult::json(json!({ "task_capsule": capsule }));
        let artifact = crate::tools::command_output_artifact::create_canonical_output_artifact(
            &turn.config.codex_home, &session.thread_id.to_string(), &canonical,
        ).await;
        if let Some(artifact_id) = artifact.artifact_id().filter(|_| {
            artifact.complete && artifact.retained_bytes == canonical.exact_bytes
                && artifact.unavailable_ranges.is_empty()
        })
            && session
                .try_register_tool_artifact_origin(
                    artifact_id.clone(),
                    call_id,
                    canonical.exact_bytes,
                    canonical.sha256.clone(),
                )
                .await
                .is_ok()
        {
            result.bootstrap_recovery = Some(json!({
                "artifact_id": artifact_id,
                "canonical_sha256": canonical.sha256,
                "canonical_bytes": canonical.exact_bytes,
                "json_pointer": "/task_capsule",
            }));
            result.task.assignment.task_capsule = None;
        }
        // If exact recovery could not be retained, preserve the inline result.
    }
    Ok(boxed_tool_output(result))
}

async fn handle_set_agent_gate(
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
    let store = coordinator.store().ok_or_else(|| {
        FunctionCallError::RespondToModel(format!(
            "{SET_AGENT_GATE_TOOL}: the typed task store is unavailable"
        ))
    })?;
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

async fn handle_amend_agent_task(
    invocation: ToolInvocation,
) -> Result<Box<dyn ToolOutput>, FunctionCallError> {
    let ToolInvocation {
        session,
        payload,
        ..
    } = invocation;
    let arguments = function_arguments(payload)?;
    let args: AmendAgentTaskArgs = parse_arguments(&arguments)?;
    let assignment_id = parse_assignment_id(AMEND_AGENT_TASK_TOOL, &args.assignment_id)?;
    let coordinator = session.services.agent_control.task_coordinator();
    let attempt = coordinator
        .amend_agent_task(assignment_id, args.into_amendment())
        .await
        .map_err(|error| task_store_error(AMEND_AGENT_TASK_TOOL, error))?;

    Ok(boxed_tool_output(AmendAgentTaskResult { attempt }))
}

async fn handle_waive_agent_gate(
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
    let coordinator = session.services.agent_control.task_coordinator();
    let store = coordinator.store().ok_or_else(|| {
        FunctionCallError::RespondToModel(format!(
            "{WAIVE_AGENT_GATE_TOOL}: the typed task store is unavailable"
        ))
    })?;
    let gate = store
        .waive_agent_gate(
            coordinator
                .root_actor()
                .map_err(|error| task_store_error(WAIVE_AGENT_GATE_TOOL, error))?,
            assignment_id,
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

async fn handle_abandon_agent_task(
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
    let args: AbandonAgentTaskArgs = parse_arguments(&arguments)?;
    let assignment_id = parse_assignment_id(ABANDON_AGENT_TASK_TOOL, &args.assignment_id)?;
    let expected_attempt_id = args.expected_attempt_id.as_deref().map(AttemptId::parse)
        .transpose().map_err(|error| task_store_error(ABANDON_AGENT_TASK_TOOL, error))?;
    let coordinator = session.services.agent_control.task_coordinator();
    let store = coordinator.store().ok_or_else(|| {
        FunctionCallError::RespondToModel(format!(
            "{ABANDON_AGENT_TASK_TOOL}: the typed task store is unavailable"
        ))
    })?;
    let receipt = store
        .abandon_agent_task_checked(
            coordinator
                .root_actor()
                .map_err(|error| task_store_error(ABANDON_AGENT_TASK_TOOL, error))?,
            assignment_id,
            expected_attempt_id,
            args.reason,
        )
        .await
        .map_err(|error| task_store_error(ABANDON_AGENT_TASK_TOOL, error))?;
    // Release only this attempt's occupancy now. A live usage owner will
    // retire the recorder after both worker exit and final accounting.
    coordinator.mark_attempt_abandoned(receipt.assignment_id, receipt.attempt_id);
    coordinator
        .maybe_emit_terminal_metrics(receipt.assignment_id, &turn.session_telemetry)
        .await;

    // Durable abandonment is authoritative. Every following step is best-effort so a missing or
    // already-dead runtime thread cannot turn a sealed result into a reported tool failure.
    let binding = match coordinator.binding_for_assignment(assignment_id) {
        Some(binding) => Some(binding),
        None => coordinator
            .get_agent_task_binding(assignment_id)
            .await
            .ok()
            .flatten(),
    };
    if let Some(binding) = binding.filter(|binding| binding.attempt_id == receipt.attempt_id) {
        let thread_id = binding
            .thread_id
            .as_deref()
            .and_then(|thread_id| ThreadId::from_string(thread_id).ok());
        let thread_id = match thread_id {
            Some(thread_id) => Some(thread_id),
            None => session
                .services
                .agent_control
                .resolve_agent_reference(
                    &turn.session_source,
                    &binding.agent_path,
                )
                .await
                .ok(),
        };
        if let Some(thread_id) = thread_id
            && coordinator
                .binding_for_assignment(receipt.assignment_id)
                .is_some_and(|current| {
                    current.attempt_id == receipt.attempt_id
                        && current.thread_id.as_deref().is_none_or(|bound| {
                            bound == thread_id.to_string()
                        })
                })
        {
            let _ = session
                .services
                .agent_control
                .interrupt_agent(thread_id)
                .await;
        }
    }
    Ok(boxed_tool_output(AbandonAgentTaskResult { receipt }))
}

fn parse_assignment_id(
    tool_name: &'static str,
    value: &str,
) -> Result<AssignmentId, FunctionCallError> {
    AssignmentId::parse(value).map_err(|error| task_store_error(tool_name, error))
}

fn task_store_error(tool_name: &'static str, error: StoreError) -> FunctionCallError {
    let lookup_rejected = tool_name == GET_AGENT_TASK_TOOL
        && matches!(
            &error,
            StoreError::InvalidUuidV7 { .. }
                | StoreError::AssignmentNotFound(_)
                | StoreError::AttemptNotFound(_)
        );
    let detail = task_store_error_detail(tool_name, error);
    let message = format!("{tool_name}: {detail}");
    if lookup_rejected {
        return FunctionCallError::structured(
            codex_protocol::tool_failure::ToolFailure::handler_refusal(
                codex_protocol::tool_failure::ToolFailureCode::InvalidInput,
                message,
                "get_agent_task_lookup",
            ),
        );
    }
    FunctionCallError::RespondToModel(message)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GetAgentTaskArgs {
    assignment_id: String,
    attempt_id: Option<String>,
    observation_limit: Option<usize>,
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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AmendAgentTaskArgs {
    assignment_id: String,
    reason: String,
    objective: Option<String>,
    acceptance_criteria: Option<Vec<AcceptanceCriterion>>,
    stop_condition: Option<String>,
}

impl AmendAgentTaskArgs {
    fn into_amendment(self) -> AttemptAmendment {
        AttemptAmendment {
            source_manifest: None,
            reason: self.reason,
            objective: self.objective,
            acceptance_criteria: self.acceptance_criteria,
            stop_condition: self.stop_condition,
        }
    }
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
    gate: WaivableGateKind,
    reason: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AbandonAgentTaskArgs {
    assignment_id: String,
    expected_attempt_id: Option<String>,
    reason: String,
}

#[derive(Debug)]
struct GetAgentTaskResult {
    task: AgentTask,
    cold_review_context: Option<ColdReviewContext>,
    receipt_handoffs: Vec<TaskReceiptHandoff>,
    handoff_recovery: Option<JsonValue>,
    bootstrap_recovery: Option<JsonValue>,
}

/// Closed task-to-task evidence transfer: no observations, tool history, or transcript.
#[derive(Debug, Serialize)]
struct TaskReceiptHandoff {
    assignment_id: AssignmentId,
    assignment_kind: AssignmentKind,
    workspace_id: String,
    current_attempt: Attempt,
    effective_contract: codex_agent_task_store::EffectiveTaskContract,
    admitted_dependency: Option<codex_agent_task_store::DependencyAdmission>,
    admitted_attempt_is_current: Option<bool>,
    receipt: Option<AgentReceipt>,
    dependency_blockers: Vec<codex_agent_task_store::DependencyBlocker>,
    validation_calls: Vec<ValidationCall>,
    unavailable_evidence_call_ids: Vec<String>,
    gates: Vec<AgentGate>,
    evidence_scope: &'static str,
}

#[derive(Serialize)]
struct ColdReviewContextWithReceipt<'a> {
    #[serde(flatten)]
    context: &'a ColdReviewContext,
    target_receipt_handoff: Option<&'a TaskReceiptHandoff>,
}

impl Serialize for GetAgentTaskResult {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut value = serializer.serialize_struct(
            "GetAgentTaskResult",
            1 + usize::from(self.cold_review_context.is_some())
                + usize::from(self.bootstrap_recovery.is_some()),
        )?;
        value.serialize_field("task", &self.task)?;
        if let Some(recovery) = &self.bootstrap_recovery {
            value.serialize_field("bootstrap_recovery", recovery)?;
        }
        if let Some(context) = &self.cold_review_context {
            value.serialize_field("cold_review_context", &ColdReviewContextWithReceipt {
                context,
                target_receipt_handoff: self.receipt_handoffs.first(),
            })?;
        }
        value.end()
    }
}

#[derive(Debug)]
struct SubmitAgentReceiptResult {
    receipt: AgentReceipt,
}

impl Serialize for SubmitAgentReceiptResult {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut value = serializer.serialize_struct("SubmitAgentReceiptResult", 2)?;
        value.serialize_field("receipt", &self.receipt)?;
        value.serialize_field(
            "completion_evidence",
            &bounded_receipt_projection(&self.receipt),
        )?;
        value.end()
    }
}

const TASK_OUTPUT_INLINE_LIMIT_BYTES: usize = 8 * 1024;
fn bounded_task_projection_metadata<T: Serialize>(
    full: &T,
    mut essential_inline: JsonValue,
    predetermined_json_pointers: Vec<codex_tools::ToolOutputProjectionJsonPointer>,
) -> Option<codex_tools::ToolOutputProjectionMetadata> {
    let spillable = serde_json::to_string(full).ok()?;
    let inline_bytes = serde_json::to_vec(&essential_inline).ok()?.len();
    if inline_bytes > TASK_OUTPUT_INLINE_LIMIT_BYTES {
        tracing::error!(
            inline_bytes,
            inline_limit = TASK_OUTPUT_INLINE_LIMIT_BYTES,
            "bounded task output projection exceeded its hard inline limit"
        );
        essential_inline = json!({
            "assignment_id": essential_inline.get("assignment_id"),
            "attempt_id": essential_inline.get("attempt_id"),
            "status": essential_inline.get("status").or_else(|| essential_inline.get("attempt_state")),
            "projection_truncated": true,
            "omitted_item_counts": essential_inline.get("omitted_item_counts"),
        });
    }
    Some(codex_tools::ToolOutputProjectionMetadata {
        outcome: codex_tools::ToolOutputOutcome::Success,
        diagnostic_class: codex_tools::ToolOutputDiagnosticClass::Normal,
        fragments: Vec::new(),
        spillable_text: vec![spillable.into()],
        essential_inline,
        requested_limit: Some(TASK_OUTPUT_INLINE_LIMIT_BYTES),
        predetermined_ranges: Vec::new(),
        predetermined_json_pointers,
    })
}

#[derive(Debug, Serialize)]
struct SetAgentGateResult {
    gate: AgentGate,
}

#[derive(Debug, Serialize)]
struct AmendAgentTaskResult {
    attempt: Attempt,
}

#[derive(Debug, Serialize)]
struct AgentAttemptResult {
    attempt: Attempt,
    receipt: Option<AgentReceipt>,
    acceptance: &'static str,
}

#[derive(Debug, Serialize)]
struct WaiveAgentGateResult {
    gate: AgentGate,
}

#[derive(Debug, Serialize)]
struct AbandonAgentTaskResult {
    receipt: AgentReceipt,
}

macro_rules! impl_json_output {
    ($output:ty, $tool_name:expr) => {
        impl ToolOutput for $output {
            fn log_preview(&self) -> String {
                tool_output_json_text(self, $tool_name)
            }

            fn success_for_logging(&self) -> bool {
                true
            }

            fn projection_metadata(&self) -> Option<codex_tools::ToolOutputProjectionMetadata> {
                crate::tools::handlers::multi_agents_common::tool_output_projection_metadata(
                    self, true,
                )
            }

            fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
                tool_output_response_item(call_id, payload, self, Some(true), $tool_name)
            }

            fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
                tool_output_code_mode_result(self, $tool_name)
            }
        }
    };
}

impl ToolOutput for GetAgentTaskResult {
    fn log_preview(&self) -> String {
        tool_output_json_text(self, GET_AGENT_TASK_TOOL)
    }

    fn log_output_stats(&self) -> Option<(usize, usize)> {
        let bytes = self.handoff_recovery.as_ref()?.get("canonical_bytes")?.as_u64()?;
        // The retained handoff and log preview serialize the same fields as
        // compact, single-line JSON. Recovery metadata is not serialized there.
        Some((usize::try_from(bytes).ok()?, 1))
    }

    fn success_for_logging(&self) -> bool {
        true
    }

    fn projection_metadata(&self) -> Option<codex_tools::ToolOutputProjectionMetadata> {
        let projection = task_projection(self);
        if !self.receipt_handoffs.is_empty() {
            // Full evaluation evidence lives in handoff_recovery's artifact;
            // do not automatically drain it back into the summary response.
            return bounded_task_projection_metadata(
                &projection,
                projection.clone(),
                Vec::new(),
            );
        }
        bounded_task_projection_metadata(
            self,
            projection,
            task_projection_json_pointers(self),
        )
    }

    fn canonical_result(&self, _payload: &ToolPayload) -> Option<codex_tools::CanonicalToolResult> {
        if !self.receipt_handoffs.is_empty() {
            return Some(codex_tools::CanonicalToolResult::json(task_projection(self)));
        }
        serde_json::to_value(self)
            .ok()
            .map(codex_tools::CanonicalToolResult::json)
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        if !self.receipt_handoffs.is_empty() {
            return tool_output_response_item(
                call_id, payload, &task_projection(self), Some(true), GET_AGENT_TASK_TOOL,
            );
        }
        let view = display::task(self.code_mode_result(payload));
        tool_output_response_item(call_id, payload, &view, Some(true), GET_AGENT_TASK_TOOL)
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
        if !self.receipt_handoffs.is_empty() {
            return task_projection(self);
        }
        tool_output_code_mode_result(self, GET_AGENT_TASK_TOOL)
    }
}

impl ToolOutput for SubmitAgentReceiptResult {
    fn log_preview(&self) -> String {
        tool_output_json_text(self, SUBMIT_AGENT_RECEIPT_TOOL)
    }

    fn success_for_logging(&self) -> bool {
        true
    }

    fn projection_metadata(&self) -> Option<codex_tools::ToolOutputProjectionMetadata> {
        bounded_task_projection_metadata(
            self,
            bounded_receipt_projection(&self.receipt),
            receipt_projection_json_pointers(&self.receipt),
        )
    }

    fn canonical_result(&self, _payload: &ToolPayload) -> Option<codex_tools::CanonicalToolResult> {
        serde_json::to_value(self)
            .ok()
            .map(codex_tools::CanonicalToolResult::json)
    }

    fn to_response_item(&self, call_id: &str, payload: &ToolPayload) -> ResponseInputItem {
        tool_output_response_item(
            call_id,
            payload,
            self,
            Some(true),
            SUBMIT_AGENT_RECEIPT_TOOL,
        )
    }

    fn code_mode_result(&self, _payload: &ToolPayload) -> JsonValue {
        tool_output_code_mode_result(self, SUBMIT_AGENT_RECEIPT_TOOL)
    }
}
impl_json_output!(SetAgentGateResult, SET_AGENT_GATE_TOOL);
impl_json_output!(AmendAgentTaskResult, AMEND_AGENT_TASK_TOOL);
impl_json_output!(AgentAttemptResult, GET_AGENT_TASK_TOOL);
impl_json_output!(WaiveAgentGateResult, WAIVE_AGENT_GATE_TOOL);
impl_json_output!(AbandonAgentTaskResult, ABANDON_AGENT_TASK_TOOL);

mod partial_result;


