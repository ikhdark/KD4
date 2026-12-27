//! Own the paired wait lifecycle: open the wait, publish its start, run it and close the published item.

use super::*;
use crate::agent::control::completion::CompletionReason;
use codex_tools::builtin_specs::WaitAgentTimeoutOptions;
use codex_agent_task_store::WakeEventId;
use codex_tools::ToolSpec;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

mod acceptance;
mod activity;
mod arguments;
mod authority;
mod automatic;
mod backlog;
mod consumer;
mod continuation;
mod cursor;
mod deltas;
mod delivery;
mod dependencies;
mod folds;
mod mailbox;
mod maintenance;
mod mode;
mod open_wait;
mod owner_state;
mod progress;
mod progress_metrics;
mod receipt_batch;
mod receivers;
mod report;
mod result;
mod selected_targets;
mod stalled;
mod wake_pages;

use activity::AgentWaitInput;
use activity::deadline_elapsed;
use activity::earliest_deadline;
use activity::wait_until_deadline;
use arguments::WaitArgs;
pub(crate) use authority::inspect_authoritative_wait_snapshot;
use mode::run_selected_mode;
use open_wait::EndedWait;
use open_wait::OpenWait;
use receivers::WaitReceivers;
use receivers::annotate_wait_receivers;
pub(crate) use result::WaitAgentResult;
use result::unopened_wait_result;

const WAIT_TRACE_TARGET: &str = module_path!();

#[derive(Default)]
pub(crate) struct Handler {
    options: WaitAgentTimeoutOptions,
    worker: bool,
}

impl Handler {
    pub(crate) fn new(options: WaitAgentTimeoutOptions, worker: bool) -> Self {
        Self { options, worker }
    }
}

impl ToolExecutor<ToolInvocation> for Handler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("wait_agent")
    }

    fn spec(&self) -> ToolSpec {
        self.options.tool_spec(self.worker)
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
        args.validate()?;
        let min_timeout_ms = turn.config.multi_agent_v2.min_wait_timeout_ms;
        let max_timeout_ms = turn.config.multi_agent_v2.max_wait_timeout_ms;
        let default_timeout_ms = turn.config.multi_agent_v2.default_wait_timeout_ms;
        let explicit_timeout_ms = WaitAgentTimeoutOptions {
            min_timeout_ms,
            max_timeout_ms,
            default_timeout_ms,
        }.validate_timeout_ms(args.timeout_ms)?;
        let maintenance_interval =
            Duration::from_millis(u64::try_from(default_timeout_ms.max(0)).unwrap_or(u64::MAX));

        let wait_started = Instant::now();
        let deadline = earliest_deadline(
            explicit_timeout_ms
                .map(|timeout_ms| wait_started + Duration::from_millis(timeout_ms as u64)),
            crate::unified_exec::nested_poll_bound(source.nested_deadline()),
        );
        let parsed_cursor = args.cursor.as_deref().map(WakeEventId::parse).transpose();
        let initial_cursor = parsed_cursor.as_ref().ok().copied().flatten();
        let unopened = |reason| unopened_wait_result(&turn, &args, initial_cursor, wait_started, reason);
        let interrupted = || {
            if deadline.is_some() && (cancellation_token.is_cancelled() || deadline_elapsed(deadline)) {
                let reason = if cancellation_token.is_cancelled() {
                    CompletionReason::Cancelled
                } else {
                    CompletionReason::TimedOut
                };
                Some(unopened(reason))
            } else {
                None
            }
        };
        let setup = async {
            let turn_state = session
                .input_queue
                .turn_state_for_sub_id(&session.active_turn, &turn.sub_id)
                .await;
            let (activity_rx, _) = session
                .input_queue
                .subscribe_agent_activity(turn_state.as_deref())
                .await;
            (turn_state, activity_rx)
        };
        let (turn_state, activity_rx) = if deadline.is_some() {
            tokio::select! {
                biased;
                _ = cancellation_token.cancelled() => return unopened(CompletionReason::Cancelled).map(boxed_tool_output),
                _ = wait_until_deadline(deadline) => return unopened(CompletionReason::TimedOut).map(boxed_tool_output),
                input = setup => input,
            }
        } else {
            setup.await
        };

        // Preserve the maintenance clock for a wait with no absolute bound.
        let wait_started = if deadline.is_none() {
            Instant::now()
        } else {
            wait_started
        };
        let mut open = OpenWait {
            session: &session,
            turn: &turn,
            cancellation_token: &cancellation_token,
            deadline,
            wait_started,
            input: AgentWaitInput {
                session: &session,
                turn_state: turn_state.as_deref(),
                receiver: activity_rx,
            },
            previous_delivery: None,
            folded_admission_events: 0,
            folded_completion_events: 0,
            nudged_assignment_ids: Vec::new(),
        };
        if let Some(result) = interrupted() {
            return result.map(boxed_tool_output);
        }
        let observation = codex_protocol::timing::observations::Span::start_queued(
            "agent_wait", &session.thread_id.to_string(), &turn.sub_id, &call_id,
            json!({"explicit_targets":args.targets.is_some(), "selected_continuation":args.continuation.is_some(),
                "mailbox_only":args.mailbox_only, "dependencies_only":args.dependencies_only}));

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
                    prompt: None,
                    model: None,
                    reasoning_effort: None,
                    agents_states: Default::default(),
                },
            )
            .await;

        // Close the published item on ordinary validation, store and cancellation errors.
        let mut result: Result<WaitAgentResult, FunctionCallError> = async {
            if let Some(result) = interrupted() {
                return result;
            }
            let parsed_cursor = parsed_cursor.map_err(|error| {
                FunctionCallError::RespondToModel(format!(
                    "wait_agent cursor is invalid or no longer retained: {error}"
                ))
            })?;
            run_selected_mode(
                &mut open,
                &args,
                parsed_cursor,
                &call_id,
                maintenance_interval,
                explicit_timeout_ms.is_some(),
            )
            .await
            .or_else(EndedWait::into_result)
        }
        .await;

        let mut receivers = WaitReceivers::default();
        if let Ok(result) = &mut result {
            open.report_sent_nudges(result);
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
                    prompt: None,
                    model: None,
                    reasoning_effort: None,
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
