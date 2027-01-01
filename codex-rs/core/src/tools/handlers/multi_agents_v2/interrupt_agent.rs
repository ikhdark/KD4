use super::*;
use super::spawn::unstarted::SpawnStage;
use codex_tools::builtin_specs::create_interrupt_agent_tool_v2;
use codex_protocol::error::CodexErr;
use codex_tools::ToolSpec;
use std::sync::Arc;

const SELF_INTERRUPT_REFUSAL: &str =
    "an agent cannot interrupt itself; return your result and let the parent interrupt you if needed";

pub(crate) struct Handler;

impl ToolExecutor<ToolInvocation> for Handler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("interrupt_agent")
    }

    fn spec(&self) -> ToolSpec {
        create_interrupt_agent_tool_v2()
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(async move {
            handle_interrupt_agent(invocation)
                .await
                .map(boxed_tool_output)
        })
    }
}

async fn handle_interrupt_agent(
    invocation: ToolInvocation,
) -> Result<InterruptAgentResult, FunctionCallError> {
    let ToolInvocation {
        session,
        step_context,
        payload,
        call_id,
        ..
    } = invocation;
    let turn = Arc::clone(&step_context.turn);
    let arguments = function_arguments(payload)?;
    let args: InterruptAgentArgs = parse_arguments(&arguments)?;
    if !turn.session_source.is_non_root_agent()
        && let Ok(path) = AgentPath::root().resolve(&args.target)
        && let Some(stage) = UnstartedSpawns::of(&session).stage_of(path.as_str())
    {
        if UnstartedSpawns::of(&session).withdraw(path.as_str()) {
            // It had no thread and no turn, so there is nothing else to stop.
            return Ok(InterruptAgentResult { previous_status: AgentStatus::PendingInit });
        }
        // It is starting right now. Interrupt it as soon as it can be.
        SpawnStage::settled(stage).await;
    }
    let agent_id = resolve_agent_target(&session, &turn, &args.target).await?;
    let receiver_agent = session
        .services
        .agent_control
        .ensure_agent_known(agent_id)
        .map_err(|err| collab_agent_error(agent_id, err))?;
    if receiver_agent
        .agent_path
        .as_ref()
        .is_some_and(AgentPath::is_root)
    {
        return Err(FunctionCallError::RespondToModel(
            "root is not a spawned agent".to_string(),
        ));
    }
    if agent_id == session.thread_id {
        return Err(FunctionCallError::RespondToModel(SELF_INTERRUPT_REFUSAL.to_string()));
    }
    let receiver_agent_path = super::target::require_agent_path(receiver_agent.agent_path.clone())?;
    let status = session.services.agent_control.get_status(agent_id).await;
    let result = match session
        .services
        .agent_control
        .interrupt_agent(agent_id)
        .await
    {
        Ok(_) | Err(CodexErr::ThreadNotFound(_)) | Err(CodexErr::InternalAgentDied) => Ok(()),
        Err(err) => Err(collab_agent_error(agent_id, err)),
    };
    result?;
    if !turn.session_source.is_non_root_agent() {
        let coordinator = session.services.agent_control.task_coordinator();
        if let Some(binding) = coordinator.binding_for_agent_path(&receiver_agent_path) {
            coordinator.claim_halted(binding.attempt_id);
        }
    }
    emit_sub_agent_activity(
        &session,
        &turn,
        SubAgentActivityItem {
            id: call_id,
            agent_thread_id: agent_id,
            agent_path: receiver_agent_path,
            kind: SubAgentActivityKind::Interrupted,
        },
    )
    .await;

    Ok(InterruptAgentResult {
        previous_status: status,
    })
}

impl CoreToolRuntime for Handler {
    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::Function { .. })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InterruptAgentArgs {
    target: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct InterruptAgentResult {
    pub(crate) previous_status: AgentStatus,
}

impl_json_output!(InterruptAgentResult, "interrupt_agent");
