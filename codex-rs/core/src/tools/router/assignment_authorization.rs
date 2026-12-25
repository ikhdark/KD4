//! Owns whether the turn's typed assignment permits a tool call.

use codex_agent_task_store::AttemptState;
use codex_tools::ToolName;

use crate::FunctionCallError;
use crate::agent::task_capabilities::CapabilityDenied;
use crate::agent::task_capabilities::CapabilityRefusals;
use crate::agent::task_capabilities::TypedToolClass;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::tools::context::ToolPayload;

pub(in crate::tools) async fn authorize_bound_typed_tool_call(
    session: &Session,
    step_context: &StepContext,
    tool_name: &ToolName,
    payload: &ToolPayload,
    class: TypedToolClass,
    semantic_name: &str,
    heartbeat: bool,
) -> Result<(), FunctionCallError> {
    let coordinator = session.services.agent_control.task_coordinator();
    let record_refusal = |_: &CapabilityDenied| {
        step_context
            .turn
            .extension_data
            .get_or_init(CapabilityRefusals::default)
            .record(semantic_name, class);
    };
    let Some(binding) = coordinator.binding_for_turn(&step_context.turn) else {
        // A deliberately unbound turn cannot acquire authority from a task
        // attached later (or bound to another thread at turn entry).
        if coordinator
            .binding_for_source(&step_context.turn.session_source)
            .is_some()
        {
            return Err(FunctionCallError::RequiredOperationBlocked(format!(
                "{}: this turn has no bound typed assignment attempt",
                tool_name.name
            )));
        }
        if step_context.turn.session_source.is_non_root_agent() {
            crate::agent::task_capabilities::authorize_assignment_tool(None, class, semantic_name, payload)
                .inspect_err(record_refusal)?;
        }
        return Ok(());
    };
    let authorization = coordinator
        .get_agent_task_authorization(binding.assignment_id)
        .await
        .map_err(|error| {
            FunctionCallError::RespondToModel(format!(
                "{}: typed assignment state is unavailable: {error}",
                tool_name.name
            ))
        })?;
    let inactive_attempt = || FunctionCallError::RequiredOperationBlocked(format!(
        "{}: the bound typed assignment attempt is no longer active",
        tool_name.name
    ));
    if authorization.current_attempt.attempt_id != binding.attempt_id
        || authorization.current_attempt.state != AttemptState::Active
    {
        return Err(inactive_attempt());
    }

    crate::agent::task_capabilities::authorize_assignment_tool(
        Some(&authorization), class, semantic_name, payload,
    )
    .inspect_err(record_refusal)?;
    if !heartbeat {
        return Ok(());
    }
    // Inherited tool permissions are intersected with the immutable assignment.
    // An authorized tool call is meaningful progress, not just liveness.
    let heartbeated = coordinator
        .heartbeat_typed_actor_binding(&binding, /*progress*/ true)
        .await
        .map_err(|error| {
            FunctionCallError::RespondToModel(format!(
                "{}: typed assignment heartbeat failed: {error}",
                tool_name.name
            ))
        })?;
    if !heartbeated {
        return Err(inactive_attempt());
    }
    Ok(())
}
