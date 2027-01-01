//! Own the paired wait lifecycle: open the wait, publish its start, run it and close the published item.

use super::*;
use codex_tools::builtin_specs::wait_agent_tool;
use codex_tools::ToolSpec;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

mod arguments;
mod authority;
mod open_wait;
mod receipt_batch;
mod receivers;
mod result;
mod result_mail;
mod root_wait;
mod stall;
mod worker_wait;

use arguments::WaitArgs;
pub(crate) use authority::inspect_authoritative_wait_snapshot;
use open_wait::AgentWaitInput;
use open_wait::OpenWait;
use open_wait::earliest_deadline;
use receivers::WaitReceivers;
use receivers::annotate_wait_receivers;
pub(crate) use result::WaitAgentResult;

/// Every known way for a wait of the root to become pointless ends it. This is for an unknown one.
const ROOT_WAIT_CEILING: Duration = Duration::from_secs(60 * 60);
const WAIT_TRACE_TARGET: &str = module_path!();

#[derive(Default)]
pub(crate) struct Handler {
    worker: bool,
}

impl Handler {
    pub(crate) fn new(worker: bool) -> Self {
        Self { worker }
    }
}

impl ToolExecutor<ToolInvocation> for Handler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("wait_agent")
    }

    fn spec(&self) -> ToolSpec {
        wait_agent_tool(self.worker)
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        // A passive wait must not exclude independent spawns or receipt reads
        // that can produce its wake. Cursor publication is already compare-and-
        // swap guarded by the store; cancellation remains owned by this handler.
        true
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl Handler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let ToolInvocation {
            session,
            step_context,
            payload,
            call_id,
            cancellation_token,
            source,
            ..
        } = invocation;
        let turn = Arc::clone(&step_context.turn);
        let arguments = function_arguments(payload)?;
        let args: WaitArgs = parse_arguments(&arguments)?;
        let worker = turn.session_source.is_non_root_agent();
        let turn_state = session
            .input_queue
            .turn_state_for_sub_id(&session.active_turn, &turn.sub_id)
            .await;
        let (receiver, _) = session
            .input_queue
            .subscribe_agent_activity(turn_state.as_deref())
            .await;
        let deadline = earliest_deadline(
            (!worker).then(|| Instant::now() + ROOT_WAIT_CEILING),
            crate::unified_exec::nested_poll_bound(source.nested_deadline()),
        );
        let mut open = OpenWait {
            session: &session,
            turn: &turn,
            cancellation_token: &cancellation_token,
            deadline,
            input: AgentWaitInput {
                session: &session,
                turn_state: turn_state.as_deref(),
                receiver,
            },
        };
        let observation = codex_protocol::timing::observations::Span::start_queued(
            "agent_wait", &session.thread_id.to_string(), &turn.sub_id, &call_id,
            json!({"explicit_targets": !args.targets().is_empty()}));
        // Once admitted, finish this paired lifecycle publication. It cannot
        // be dropped safely between the rollout append and live delivery.
        session
            .emit_collab_wait_started(
                &turn,
                CollabAgentToolCallItem {
                    id: call_id.clone(),
                    tool: CollabAgentTool::Wait,
                    status: CollabAgentToolCallStatus::InProgress,
                    sender_thread_id: session.thread_id,
                    receiver_thread_ids: Vec::new(),
                    receiver_agents: Vec::new(),
                    agents_states: Default::default(),
                },
            )
            .await;

        // Close the published item on ordinary validation, store and cancellation errors.
        let mut result = if worker {
            worker_wait::wait_for_root(&mut open).await
        } else {
            session.services.agent_control.start_upkeep(&session, &turn);
            root_wait::wait_for_workers(&mut open, &args, &call_id).await
        };

        let mut receivers = WaitReceivers::default();
        if let Ok(result) = &mut result {
            receivers = annotate_wait_receivers(&session, result, deadline, &cancellation_token).await;
        }
        observation.finish(if result.is_ok() {"returned"} else {"failed"},
            json!({"receiver_thread_ids":receivers.thread_ids,
                "receiver_enrichment_incomplete":receivers.enrichment_incomplete,
                "join_scope":"observed_wait_result_not_all_descendants"}));
        session
            .emit_collab_wait_completed(
                &turn,
                CollabAgentToolCallItem {
                    id: call_id,
                    tool: CollabAgentTool::Wait,
                    status: if result.is_ok() {
                        CollabAgentToolCallStatus::Completed
                    } else {
                        CollabAgentToolCallStatus::Failed
                    },
                    sender_thread_id: session.thread_id,
                    receiver_thread_ids: receivers.thread_ids,
                    receiver_agents: receivers.agents,
                    agents_states: receivers.states,
                },
            )
            .await;

        result.map(boxed_tool_output)
    }
}

impl CoreToolRuntime for Handler {
    fn delegates_workspace_admission(&self) -> bool {
        // AgentControl and the task store own event waiting and cursor commits.
        // A checkout lease here blocks the control calls that can end the wait.
        true
    }

    fn only_observes(&self, _payload: &ToolPayload) -> bool {
        true
    }

    fn waits_for_runtime_cancellation(&self) -> bool {
        true
    }

    fn cancellation_requires_commit_barrier(&self) -> bool {
        // Let cooperative cancellation close the published item before TurnAborted.
        true
    }

    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::Function { .. })
    }
}
