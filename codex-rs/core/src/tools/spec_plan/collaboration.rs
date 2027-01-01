use crate::agent::task_capabilities::TypedToolClass;
use crate::tools::context::ToolInvocation;
use crate::tools::exposure::AgentSurfaceStage;
use codex_tools::builtin_specs::SpawnAgentToolOptions;
use crate::tools::handlers::multi_agents_v2::AbandonAgentTaskHandler;
use crate::tools::handlers::multi_agents_v2::AmendAgentTaskHandler;
use crate::tools::handlers::multi_agents_v2::FollowupTaskHandler as FollowupTaskHandlerV2;
use crate::tools::handlers::multi_agents_v2::GetAgentTaskHandler;
use crate::tools::handlers::multi_agents_v2::GetAgentPartialResultHandler;
use crate::tools::handlers::multi_agents_v2::PublishAgentPartialResultHandler;
use crate::tools::handlers::multi_agents_v2::InterruptAgentHandler;
use crate::tools::handlers::multi_agents_v2::ListAgentsHandler as ListAgentsHandlerV2;
use crate::tools::handlers::multi_agents_v2::SendMessageHandler as SendMessageHandlerV2;
use crate::tools::handlers::multi_agents_v2::SetAgentGateHandler;
use crate::tools::handlers::multi_agents_v2::SpawnAgentHandler as SpawnAgentHandlerV2;
use crate::tools::handlers::multi_agents_v2::SubmitAgentReceiptHandler;
use crate::tools::handlers::multi_agents_v2::WaitAgentHandler as WaitAgentHandlerV2;
use crate::tools::handlers::multi_agents_v2::WaiveAgentGateHandler;
use crate::tools::registry::CoreToolRuntime;
use crate::tools::registry::ToolExposure;
use codex_tools::ResponsesApiNamespace;
use codex_tools::ResponsesApiNamespaceTool;
use codex_tools::ToolExecutor;
use codex_tools::ToolName;
use codex_tools::ToolSearchInfo;
use codex_tools::ToolSpec;
use std::sync::Arc;
use tracing::instrument;

use super::CoreToolPlanContext;
use super::PlannedTools;
use tracing::warn;

const MULTI_AGENT_V2_NAMESPACE: &str = "agents";
const MULTI_AGENT_V2_NAMESPACE_DESCRIPTION: &str = "Coordinate agents and their tasks.";

#[instrument(target = "codex_core::tools::spec_plan", level = "trace", skip_all)]
pub(super) fn add_collaboration_tools(context: &CoreToolPlanContext<'_>, planned_tools: &mut PlannedTools) {
    let turn_context = context.step_context.turn.as_ref();
    let worker = turn_context.session_source.is_non_root_agent();
    let can_spawn = !worker && context.step_context.environments.primary().is_some();
    let agent_surface_stage = context.exposure_identity.agent_surface_stage;
    if agent_surface_stage != AgentSurfaceStage::Prohibited {
        // Agent coordination is a core-owned top-level control: the model
        // spawns, wakes and waits for agents directly, never from a cell.
        // Messages, and the grouped operations in `CELL_OPERATIONS`, run in cells as well.
        let exposure = ToolExposure::DirectModelOnly;
        if can_spawn {
            planned_tools.add_arc_with_exposure_and_authorization_class(
                multi_agent_v2_handler(
                    SpawnAgentHandlerV2::new(SpawnAgentToolOptions {
                        single_assignment_only: !context.exposure_identity.spawn_batch_available,
                    }),
                ),
                exposure,
                TypedToolClass::RootTaskControl,
            );
        }
        planned_tools.add_arc_with_exposure_and_authorization_class(
            multi_agent_v2_handler(SendMessageHandlerV2),
            exposure,
            TypedToolClass::AgentCommunication,
        );
        planned_tools.add_with_authorization_class(
            SendMessageHandlerV2,
            TypedToolClass::AgentCommunication,
        );
        planned_tools.add_arc_with_exposure_and_authorization_class(
            multi_agent_v2_handler(FollowupTaskHandlerV2),
            exposure,
            TypedToolClass::RootTaskControl,
        );
        planned_tools.add_arc_with_exposure_and_authorization_class(
            multi_agent_v2_handler(
                WaitAgentHandlerV2::new(worker),
            ),
            exposure,
            TypedToolClass::AgentCommunication,
        );
        planned_tools.add_arc_with_exposure_and_authorization_class(
            multi_agent_v2_handler(InterruptAgentHandler),
            exposure,
            TypedToolClass::RootTaskControl,
        );
        planned_tools.add_arc_with_exposure_and_authorization_class(
            multi_agent_v2_handler(ListAgentsHandlerV2),
            exposure,
            TypedToolClass::AgentCommunication,
        );
        if agent_surface_stage != AgentSurfaceStage::TypedAdministration {
            return;
        }
        planned_tools.add_arc_with_exposure_and_authorization_class(
            multi_agent_v2_handler(GetAgentTaskHandler { worker }),
            exposure,
            TypedToolClass::OwnTask,
        );
        planned_tools.add_arc_with_exposure_and_authorization_class(
            multi_agent_v2_handler(GetAgentPartialResultHandler),
            exposure,
            TypedToolClass::OwnTask,
        );
        planned_tools.add_arc_with_exposure_and_authorization_class(
            multi_agent_v2_handler(SetAgentGateHandler),
            exposure,
            TypedToolClass::OwnTask,
        );
        if worker {
            planned_tools.add_arc_with_exposure_and_authorization_class(
                multi_agent_v2_handler(PublishAgentPartialResultHandler),
                exposure,
                TypedToolClass::OwnTask,
            );
            planned_tools.add_arc_with_exposure_and_authorization_class(
                multi_agent_v2_handler(SubmitAgentReceiptHandler),
                exposure,
                TypedToolClass::OwnTask,
            );
        }
        planned_tools.add_arc_with_exposure_and_authorization_class(
            multi_agent_v2_handler(AmendAgentTaskHandler),
            exposure,
            TypedToolClass::RootTaskControl,
        );
        planned_tools.add_arc_with_exposure_and_authorization_class(
            multi_agent_v2_handler(WaiveAgentGateHandler),
            exposure,
            TypedToolClass::RootTaskControl,
        );
        planned_tools.add_arc_with_exposure_and_authorization_class(
            multi_agent_v2_handler(AbandonAgentTaskHandler),
            exposure,
            TypedToolClass::RootTaskControl,
        );
    }
}

fn multi_agent_v2_handler(
    handler: impl CoreToolRuntime + 'static,
) -> Arc<dyn CoreToolRuntime> {
    Arc::new(AgentsNamespace { handler: Arc::new(handler) })
}

struct AgentsNamespace {
    handler: Arc<dyn CoreToolRuntime>,
}

impl ToolExecutor<ToolInvocation> for AgentsNamespace {
    fn tool_name(&self) -> ToolName {
        ToolName::namespaced(MULTI_AGENT_V2_NAMESPACE, self.handler.tool_name().name)
    }

    fn spec(&self) -> ToolSpec {
        match self.handler.spec() {
            ToolSpec::Function(tool) => ToolSpec::Namespace(ResponsesApiNamespace {
                name: MULTI_AGENT_V2_NAMESPACE.to_string(),
                description: MULTI_AGENT_V2_NAMESPACE_DESCRIPTION.to_string(),
                tools: vec![ResponsesApiNamespaceTool::Function(tool)],
            }),
            spec => spec,
        }
    }

    fn exposure(&self) -> ToolExposure {
        self.handler.exposure()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        self.handler.supports_parallel_tool_calls()
    }

    fn search_info_for_registered_spec(
        &self,
        registered_spec: &ToolSpec,
    ) -> Option<ToolSearchInfo> {
        self.handler
            .search_info_for_registered_spec(registered_spec)
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        self.handler.handle(invocation)
    }
}

impl CoreToolRuntime for AgentsNamespace {
    fn terminal_failure_reuse(&self) -> crate::tools::registry::TerminalFailureReuse {
        self.handler.terminal_failure_reuse()
    }

    // The namespace changes only the model-facing name. Classification and
    // hook matching keep the wrapped handler's identity.
    fn semantic_tool_name(&self) -> ToolName {
        self.handler.semantic_tool_name()
    }

    fn pre_tool_use_hook_name(
        &self,
        _tool_name: &ToolName,
        payload: &crate::tools::context::ToolPayload,
    ) -> Option<crate::tools::hook_names::HookToolName> {
        self.handler
            .pre_tool_use_hook_name(&self.handler.tool_name(), payload)
    }

    fn post_tool_use_hook_name(
        &self,
        invocation: &ToolInvocation,
    ) -> Option<crate::tools::hook_names::HookToolName> {
        self.handler.post_tool_use_hook_name(&ToolInvocation {
            tool_name: self.handler.tool_name(),
            ..invocation.clone()
        })
    }

    fn delegates_workspace_admission(&self) -> bool {
        self.handler.delegates_workspace_admission()
    }

    fn only_observes(&self, payload: &crate::tools::context::ToolPayload) -> bool {
        self.handler.only_observes(payload)
    }

    fn waits_for_runtime_cancellation(&self) -> bool {
        self.handler.waits_for_runtime_cancellation()
    }

    fn cancellation_requires_commit_barrier(&self) -> bool {
        self.handler.cancellation_requires_commit_barrier()
    }

    fn matches_kind(&self, payload: &crate::tools::context::ToolPayload) -> bool {
        self.handler.matches_kind(payload)
    }
}
