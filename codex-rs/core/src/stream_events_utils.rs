//! Handling one completed model output item: route tool calls, record messages, reject malformed searches. Rename the file to output_item_completion.rs when applying, because the present name states no concern.

mod client_publication;
mod mailbox_deferral;
mod recorder;
mod turn_items;

pub(crate) use recorder::OrderedResponseItemRecorder;

use std::pin::Pin;
use std::sync::Arc;

use codex_extension_api::ExtensionData;
use codex_protocol::items::TurnItem;
use tokio_util::sync::CancellationToken;

use crate::session::session::Session;
use crate::session::turn::reconcile_turn_progress_event;
use crate::session::turn_context::TurnContext;
use crate::tools::parallel::ToolCallCompletion;
use crate::tools::parallel::ToolCallRuntime;
use crate::tools::router::ToolCall;
use crate::tools::router::ToolCallBuildError;
use crate::tools::router::ToolRouter;
use crate::tools::tool_dispatch_trace::ToolDispatchTiming;
use codex_command_analysis::command_mutation::CommandWorkspaceAccess;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::ToolExecutionId;
use codex_protocol::protocol::TurnTimingToolCallSource;
use futures::Future;
use tokio::time::Instant;
use tracing::instrument;
pub(crate) use client_publication::DeferredFinalOutput;
pub(crate) use client_publication::deferred_final_output;
pub(crate) use client_publication::emit_synthetic_item_start;
pub(crate) use client_publication::publish_deferred_final_output;
pub(crate) use turn_items::FinalizedAssistantOutput;
pub(crate) use turn_items::FinalizedTurnItemFacts;
pub(crate) use turn_items::TurnItemContributorPolicy;
pub(crate) use turn_items::finalize_non_tool_response_item;
pub(crate) use turn_items::handle_non_tool_response_item;
pub(crate) use turn_items::last_assistant_message_from_item;
use mailbox_deferral::completed_item_defers_mailbox_delivery_to_next_turn;

// Child modules log under this module's path, so existing log filters keep matching.
const LOG_TARGET: &str = module_path!();

fn tool_call_arguments_length(call: &ToolCall) -> usize {
    call.payload.log_payload().len()
}

pub(crate) use codex_turn_timing::raw_assistant_output_text_from_item;

/// Handle a completed output item from the model stream, recording it and
/// queuing any tool execution futures. This records items immediately so
/// history and rollout stay in sync even if the turn is later cancelled.
pub(crate) type InFlightFuture<'f> =
    Pin<Box<dyn Future<Output = Result<ToolCallCompletion>> + Send + 'f>>;

pub(crate) struct InFlightToolCall {
    pub(crate) call: ToolCall,
    pub(crate) call_id: String,
    pub(crate) execution_id: ToolExecutionId,
    pub(crate) timing: Arc<ToolDispatchTiming>,
    future: InFlightFuture<'static>,
}

pub(crate) struct InFlightToolResult {
    pub(crate) call: ToolCall,
    pub(crate) call_id: String,
    pub(crate) execution_id: ToolExecutionId,
    pub(crate) timing: Arc<ToolDispatchTiming>,
    pub(crate) result: Result<ToolCallCompletion>,
}

impl InFlightToolCall {
    pub(crate) async fn into_future(self) -> InFlightToolResult {
        let result = self.future.await;
        self.timing.mark_relay_enqueue();
        if let Some(turn_timing_state) = self.timing.turn_timing_state() {
            reconcile_turn_progress_event(&turn_timing_state, 1, "relay enqueue");
        }
        InFlightToolResult {
            call: self.call,
            call_id: self.call_id,
            execution_id: self.execution_id,
            timing: self.timing,
            result,
        }
    }
}

#[derive(Default)]
pub(crate) struct OutputItemResult {
    pub last_agent_message: Option<String>,
    pub assistant_output: Option<FinalizedAssistantOutput>,
    pub needs_follow_up: bool,
    pub tool_future: Option<InFlightToolCall>,
    pub eager_read_eligible: bool,
}

pub(crate) struct HandleOutputCtx {
    pub sess: Arc<Session>,
    pub turn_context: Arc<TurnContext>,
    pub turn_store: Arc<ExtensionData>,
    pub tool_runtime: ToolCallRuntime,
    pub cancellation_token: CancellationToken,
    pub waiting_tool_cancellation_token: CancellationToken,
    pub response_item_recorder: OrderedResponseItemRecorder,
}

#[instrument(level = "trace", skip_all)]
pub(crate) async fn handle_output_item_done(
    ctx: &mut HandleOutputCtx,
    mut item: ResponseItem,
    previously_active_item: Option<TurnItem>,
    earlier_tool_calls_eligible: &mut bool,
) -> Result<OutputItemResult> {
    let item_accepted_at = Instant::now();
    let mut output = OutputItemResult::default();
    ctx.response_item_recorder
        .normalize_call_id(&ctx.sess, &mut item)
        .await;

    let tool_call = ToolRouter::build_tool_call(&item);
    // Malformed client searches must hit the same terminal-only fence as
    // valid calls, before recording a rejection or a synthetic tool result.
    if !matches!(&tool_call, Ok(None))
        || matches!(&item, ResponseItem::ToolSearchCall { execution, .. } if execution == codex_protocol::models::CLIENT_TOOL_EXECUTION)
    {
        ctx.tool_runtime
            .ensure_execution_allowed()
            .map_err(|error| CodexErr::Fatal(error.to_string()))?;
    }

    match tool_call {
        // The model emitted a tool call; admit it, persist it, and queue the tool execution.
        Ok(Some(call)) => {
            ctx.turn_context
                .turn_timing_state
                .record_model_emitted_tool_call();

            if ctx
                .response_item_recorder
                .accepted_tool_call_replay(&call)
                .await
                == Some(true)
            {
                tracing::debug!(
                    call_id = %call.call_id,
                    tool_name = %call.tool_name,
                    "ignored exact replay of an accepted tool call"
                );
                return Ok(output);
            }

            let call_id = call.call_id.clone();
            if ctx.response_item_recorder.state.lock().await.rejected_search_arguments.contains_key(&call_id) {
                return Err(CodexErr::Fatal(format!("tool call `{call_id}` conflicts with a previously recorded search rejection")));
            }
            if ctx
                .turn_context
                .turn_timing_state
                .reject_duplicate_tool_call_id_if_accepted(
                    &call_id,
                    TurnTimingToolCallSource::Direct,
                )
            {
                return Err(CodexErr::Fatal(format!(
                    "refusing tool call `{call_id}` because the same call ID was already accepted in this model generation"
                )));
            }
            let mut next_earlier_tool_calls_eligible = *earlier_tool_calls_eligible;
            let native_analysis_cwd = ctx
                .tool_runtime
                .native_workspace_analysis_cwd(&call.payload);
            let analysis_cwd = native_analysis_cwd.as_ref().map_or_else(
                || ctx.turn_context.config.cwd.to_path_buf(),
                codex_utils_absolute_path::AbsolutePathBuf::to_path_buf,
            );
            let (admission, command_access) =
                crate::tool_history::classify_workspace_tool_call_at_admission(
                    call.tool_name.name.to_string(),
                    call.payload.clone(),
                    analysis_cwd,
                    native_analysis_cwd.is_some(),
                )
                .await
                .map_err(|error| CodexErr::Fatal(crate::tools::parallel::workspace_admission_error(error)))?;
            output.eager_read_eligible = ctx.tool_runtime.take_eager_read_eligibility_with_proof(
                &call,
                &mut next_earlier_tool_calls_eligible,
                command_access == CommandWorkspaceAccess::ReadOnly,
            );
            let timing = ctx
                .tool_runtime
                .create_tool_dispatch_timing(item_accepted_at, output.eager_read_eligible);
            let execution_id = timing.execution_id().clone();
            let accepted = ctx.turn_context.tool_call_acceptance.try_accept(|| {
                ctx.turn_context
                    .turn_timing_state
                    .try_record_accepted_tool_call(
                        &call_id,
                        &execution_id,
                        TurnTimingToolCallSource::Direct,
                        None,
                        call.tool_name.name.as_str(),
                    )
            });
            if !accepted {
                return Err(CodexErr::Fatal(format!(
                    "refusing tool call `{call_id}` because acceptance was sealed or the same call ID was already accepted in this model generation"
                )));
            }
            *earlier_tool_calls_eligible = next_earlier_tool_calls_eligible;
            ctx.response_item_recorder
                .record_accepted_tool_call(call.clone())
                .await;
            ctx.sess
                .input_queue
                .accept_mailbox_delivery_for_current_turn(
                    &ctx.sess.active_turn,
                    &ctx.turn_context.sub_id,
                )
                .await;
            tracing::info!(
                thread_id = %ctx.sess.thread_id,
                tool_name = %call.tool_name,
                call_id = %call.call_id,
                arguments_length = tool_call_arguments_length(&call),
                "ToolCall"
            );

            let persistence_barrier = ctx
                .response_item_recorder
                .enqueue(
                    Arc::clone(&ctx.sess),
                    Arc::clone(&ctx.turn_context),
                    item,
                    Vec::new(),
                    None,
                )
                .await;

            let cancellation_token = if call.tool_name == codex_tools::ToolName::plain("request_user_input") {
                ctx.waiting_tool_cancellation_token.child_token()
            } else {
                ctx.cancellation_token.child_token()
            };
            let tool_runtime = ctx.tool_runtime.clone();
            let accepted_call = call.clone();
            let future_timing = Arc::clone(&timing);
            let authoring_epoch = ctx.sess.input_queue.incorporated_user_intent_epoch();
            // Call history is the admission boundary, including hooks and tools
            // whose apparent read-only payload can still invoke effectful work.
            let completion = async move {
                persistence_barrier.await.map_err(CodexErr::Fatal)?;
                tool_runtime.handle_model_tool_call_with_admission(
                    call,
                    cancellation_token,
                    future_timing,
                    Some((admission, command_access)),
                    authoring_epoch,
                ).await
            };
            let tool_future: InFlightFuture<'static> = Box::pin(completion);

            output.needs_follow_up = true;
            output.tool_future = Some(InFlightToolCall {
                call: accepted_call,
                call_id,
                execution_id,
                timing,
                future: tool_future,
            });
        }
        // No tool call: convert messages/reasoning into turn items and mark them as complete.
        Ok(None) => {
            let finalized_turn_item = finalize_non_tool_response_item(
                ctx.sess.as_ref(),
                TurnItemContributorPolicy::Run(ctx.turn_store.as_ref()),
                &item,
            )
            .await;
            let finalized_facts = finalized_turn_item
                .as_ref()
                .map(|finalized| finalized.facts.clone());
            if let Some(finalized_turn_item) = finalized_turn_item {
                // A message already streamed before plan work began must still
                // close normally; known-debt finals never start streaming.
                if previously_active_item.is_none()
                    && let Some(buffer) = deferred_final_output(
                        &ctx.turn_context, &finalized_turn_item.turn_item,
                    )
                {
                    buffer.items.lock().await.push(finalized_turn_item.turn_item);
                } else {
                    if previously_active_item.is_none() {
                        emit_synthetic_item_start(
                            ctx.sess.as_ref(),
                            &ctx.turn_context,
                            &finalized_turn_item.turn_item,
                        )
                        .await;
                    }

                    ctx.sess
                        .emit_turn_item_completed(&ctx.turn_context, finalized_turn_item.turn_item)
                        .await;
                }
            }
            drop(
                ctx.response_item_recorder
                    .enqueue(
                        Arc::clone(&ctx.sess),
                        Arc::clone(&ctx.turn_context),
                        item,
                        Vec::new(),
                        finalized_facts.clone(),
                    )
                    .await,
            );

            if let Some(facts) = finalized_facts {
                output.last_agent_message = facts.last_agent_message;
                output.assistant_output = facts.assistant_output;
            }
        }
        // Preserve the tool-search response shape and call ID when argument parsing fails.
        Err(ToolCallBuildError::ToolSearchArguments { call_id, message }) => {
            if let ResponseItem::ToolSearchCall { arguments, .. } = &item {
                {
                    let mut state = ctx.response_item_recorder.state.lock().await;
                    if state.accepted_tool_calls.contains_key(&call_id) {
                        return Err(CodexErr::Fatal(format!("malformed search conflicts with accepted call `{call_id}`")));
                    }
                    if let Some(previous) = state.rejected_search_arguments.get(&call_id) {
                        if previous == arguments {
                            *earlier_tool_calls_eligible = false;
                            return Ok(output);
                        }
                        return Err(CodexErr::Fatal(format!("conflicting malformed search reuses call ID `{call_id}`")));
                    }
                    state.rejected_search_arguments.insert(call_id.clone(), arguments.clone());
                }
                ctx.tool_runtime.record_rejected_tool_call(
                    &codex_tools::ToolName::plain("tool_search"),
                    &codex_tools::ToolPayload::Function {
                        arguments: arguments.to_string(),
                    },
                    &call_id,
                    &message,
                );
            }
            let failure_detail = ToolCallRuntime::search_failure_detail_for_call_id(
                &call_id,
                &crate::tools::handlers::argument_refusal(message, "search_arguments"),
            );
            let response = codex_tools::CodeModeToolSearchStatus::Incomplete
                .response_item(call_id, Vec::new(), None);
            // A malformed tool item is deferred and closes the eager prefix for
            // every later call in this model response.
            *earlier_tool_calls_eligible = false;
            drop(
                ctx.response_item_recorder
                    .enqueue(
                        Arc::clone(&ctx.sess),
                        Arc::clone(&ctx.turn_context),
                        item,
                        vec![response.into(), failure_detail],
                        None,
                    )
                    .await,
            );

            output.needs_follow_up = true;
        }
    }

    Ok(output)
}
