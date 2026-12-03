use std::collections::BTreeMap;
use std::pin::Pin;
use std::sync::Arc;

use codex_extension_api::ExtensionData;
use codex_protocol::ResponseItemId;
use codex_protocol::config_types::ModeKind;
use codex_protocol::items::ImageGenerationItem;
use codex_protocol::items::TurnItem;
use tokio_util::sync::CancellationToken;

use crate::parse_turn_item;
use crate::session::session::Session;
use crate::session::turn::reconcile_turn_progress_event;
use crate::session::turn_context::TurnContext;
use crate::tools::parallel::ToolCallCompletion;
use crate::tools::parallel::ToolCallRuntime;
use crate::tools::router::ToolCall;
use crate::tools::router::ToolCallBuildError;
use crate::tools::router::ToolRouter;
use crate::tools::tool_dispatch_trace::ToolDispatchTiming;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use codex_protocol::models::MessagePhase;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::ToolExecutionId;
use codex_protocol::protocol::TurnTimingToolCallSource;
use codex_utils_stream_parser::strip_proposed_plan_blocks;
use futures::Future;
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::future::Shared;
use tokio::sync::Mutex;
use tokio::time::Instant;
use tracing::debug;
use tracing::instrument;
use tracing::warn;

fn tool_call_arguments_length(call: &ToolCall) -> usize {
    call.payload.log_payload().len()
}

fn strip_hidden_assistant_markup(text: String, plan_mode: bool) -> String {
    if plan_mode {
        strip_proposed_plan_blocks(&text)
    } else {
        text
    }
}

pub(crate) use codex_turn_timing::raw_assistant_output_text_from_item;

pub(crate) async fn record_completed_response_item_with_finalized_facts(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    item: &ResponseItem,
    finalized_facts: Option<&FinalizedTurnItemFacts>,
) -> std::io::Result<()> {
    sess.record_conversation_items_ordered(turn_context, std::slice::from_ref(item))
        .await?;
    let defers_mailbox_delivery = finalized_facts.map_or_else(
        || {
            completed_item_defers_mailbox_delivery_to_next_turn(
                item,
                turn_context.collaboration_mode.mode == ModeKind::Plan,
            )
        },
        |facts| facts.defers_mailbox_delivery_to_next_turn,
    );
    if defers_mailbox_delivery {
        sess.input_queue
            .defer_mailbox_delivery_to_next_turn(&sess.active_turn, &turn_context.sub_id)
            .await;
    }
    Ok(())
}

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

/// Turn-local client publication only. Authored history and finalized facts
/// retain their existing owner; rejected candidates never become completed UI items.
#[derive(Default)]
pub(crate) struct DeferredFinalOutput {
    items: Mutex<Vec<TurnItem>>,
}

pub(crate) fn deferred_final_output(
    turn: &TurnContext,
    item: &TurnItem,
) -> Option<Arc<DeferredFinalOutput>> {
    match item {
        TurnItem::AgentMessage(message)
            if !matches!(message.phase, Some(MessagePhase::Commentary | MessagePhase::PartialAnswer)) =>
        {
            turn.extension_data.get::<DeferredFinalOutput>()
        }
        _ => None,
    }
}

pub(crate) async fn publish_deferred_final_output(
    sess: &Session,
    turn: &TurnContext,
    accepted_item_id: &str,
) {
    let Some(buffer) = turn.extension_data.remove::<DeferredFinalOutput>() else {
        return;
    };
    // Never hold the buffer lock while acquiring session/event locks.
    let items = std::mem::take(&mut *buffer.items.lock().await);
    for item in items.into_iter().filter(|item| item.id() == accepted_item_id) {
        sess.emit_turn_item_started(turn, &item).await;
        emit_finalized_assistant_text_replay(sess, turn, &item).await;
        sess.emit_turn_item_completed(turn, item).await;
    }
}

/// Return withheld final items to the turn's buffer, so an answer released
/// unchanged publishes through the normal accepted-message path.
pub(crate) async fn restore_deferred_final_output(turn: &TurnContext, withheld: &DeferredFinalOutput) {
    let items = std::mem::take(&mut *withheld.items.lock().await);
    if items.is_empty() {
        return;
    }
    let buffer = turn.extension_data.get_or_init(DeferredFinalOutput::default);
    buffer.items.lock().await.extend(items);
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

type ResponseItemPersistenceBarrier = Shared<BoxFuture<'static, std::result::Result<(), String>>>;

#[derive(Default)]
struct OrderedResponseItemRecorderState {
    required_tail: Option<ResponseItemPersistenceBarrier>,
    auxiliary_tail: Option<ResponseItemPersistenceBarrier>,
    accepted_tool_calls: BTreeMap<String, ToolCall>,
    rejected_search_arguments: BTreeMap<String, serde_json::Value>,
    prior_call_ids: Option<std::collections::HashSet<String>>,
    call_id_remaps: BTreeMap<String, String>,
}

#[derive(Clone)]
pub(crate) struct OrderedResponseItemRecorder {
    state: Arc<Mutex<OrderedResponseItemRecorderState>>,
    capacity: Arc<tokio::sync::Semaphore>,
}

impl Default for OrderedResponseItemRecorder {
    fn default() -> Self {
        Self {
            state: Arc::default(),
            capacity: Arc::new(tokio::sync::Semaphore::new(32)),
        }
    }
}

impl OrderedResponseItemRecorder {
    async fn normalize_call_id(&self, sess: &Session, item: &mut ResponseItem) {
        let Some((_, is_call, raw_id)) = crate::tool_occurrence::identity(item) else {
            return;
        };
        let raw_id = raw_id.to_string();
        // Never hold the recorder lock while acquiring session state.
        let needs_history = is_call && self.state.lock().await.prior_call_ids.is_none();
        let prior = if needs_history {
            Some(sess.reserved_tool_call_ids().await)
        } else {
            None
        };
        let mut state = self.state.lock().await;
        if let Some(prior) = prior {
            state.prior_call_ids.get_or_insert(prior);
        }
        let mapped = if let Some(mapped) = state.call_id_remaps.get(&raw_id) {
            mapped.clone()
        } else if is_call {
            let ids = state.prior_call_ids.get_or_insert_default();
            let mut mapped = raw_id.clone();
            while !ids.insert(mapped.clone()) {
                mapped = format!("call_{}", uuid::Uuid::new_v4().simple());
            }
            state.call_id_remaps.insert(raw_id, mapped.clone());
            mapped
        } else {
            return;
        };
        crate::tool_occurrence::set_call_id(item, mapped);
    }

    async fn accepted_tool_call_replay(&self, call: &ToolCall) -> Option<bool> {
        self.state
            .lock()
            .await
            .accepted_tool_calls
            .get(&call.call_id)
            .map(|accepted| accepted == call)
    }

    async fn record_accepted_tool_call(&self, call: ToolCall) {
        self.state
            .lock()
            .await
            .accepted_tool_calls
            .insert(call.call_id.clone(), call);
    }

    pub(crate) async fn enqueue(
        &self,
        sess: Arc<Session>,
        turn_context: Arc<TurnContext>,
        item: ResponseItem,
        following_items: Vec<ResponseItem>,
        finalized_facts: Option<FinalizedTurnItemFacts>,
    ) -> ResponseItemPersistenceBarrier {
        let permit = Arc::clone(&self.capacity).acquire_owned().await
            .unwrap_or_else(|_| unreachable!("response recorder capacity is never closed"));
        let mut state = self.state.lock().await;
        let preceding_required = state.required_tail.clone();
        let preceding_auxiliary = state.auxiliary_tail.clone();
        let defers_mailbox_delivery = finalized_facts.as_ref().map_or_else(
            || {
                completed_item_defers_mailbox_delivery_to_next_turn(
                    &item,
                    turn_context.collaboration_mode.mode == ModeKind::Plan,
                )
            },
            |facts| facts.defers_mailbox_delivery_to_next_turn,
        );
        let required_sess = Arc::clone(&sess);
        let required_turn_context = Arc::clone(&turn_context);
        let required_barrier = async move {
            if let Some(preceding) = preceding_required {
                preceding.await?;
            }
            let mut items = Vec::with_capacity(1 + following_items.len());
            items.push(item);
            items.extend(following_items);
            required_sess
                .record_conversation_items_ordered(&required_turn_context, &items)
                .await
                .map_err(|error| error.to_string())
        }
        .boxed()
        .shared();
        let required_for_auxiliary = required_barrier.clone();
        let auxiliary_barrier = async move {
            let _permit = permit;
            let (preceding, required) = tokio::join!(
                async {
                    match preceding_auxiliary {
                        Some(preceding) => preceding.await,
                        None => Ok(()),
                    }
                },
                required_for_auxiliary,
            );
            preceding?;
            required?;
            if defers_mailbox_delivery {
                sess.input_queue
                    .defer_mailbox_delivery_to_next_turn(&sess.active_turn, &turn_context.sub_id)
                    .await;
            }
            Ok(())
        }
        .boxed()
        .shared();
        state.required_tail = Some(required_barrier.clone());
        state.auxiliary_tail = Some(auxiliary_barrier.clone());
        drop(tokio::spawn(auxiliary_barrier));
        required_barrier
    }

    /// Wait only for conversation publication, not auxiliary delivery bookkeeping.
    pub(crate) async fn flush_required(&self) -> codex_protocol::error::Result<()> {
        let tail = self.state.lock().await.required_tail.clone();
        if let Some(tail) = tail {
            tail.await.map_err(CodexErr::Fatal)?;
        }
        Ok(())
    }

    pub(crate) async fn flush(&self) -> codex_protocol::error::Result<()> {
        let tail = self.state.lock().await.auxiliary_tail.clone();
        if let Some(tail) = tail {
            tail.await.map_err(CodexErr::Fatal)?;
        }
        Ok(())
    }

}

pub(crate) async fn apply_turn_item_contributors(
    sess: &Session,
    turn_store: &ExtensionData,
    item: &mut TurnItem,
) {
    let contributors = sess.services.extensions.turn_item_contributors().to_vec();
    for contributor in contributors {
        if let Err(err) = contributor
            .contribute(&sess.services.thread_extension_data, turn_store, item)
            .await
        {
            warn!("turn item contributor failed: {err}");
        }
    }
}

pub(crate) enum TurnItemContributorPolicy<'a> {
    Skip,
    Run(&'a ExtensionData),
}

#[derive(Debug)]
pub(crate) struct FinalizedTurnItem {
    pub(crate) turn_item: TurnItem,
    pub(crate) facts: FinalizedTurnItemFacts,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct FinalizedTurnItemFacts {
    pub(crate) last_agent_message: Option<String>,
    pub(crate) assistant_output: Option<FinalizedAssistantOutput>,
    pub(crate) defers_mailbox_delivery_to_next_turn: bool,
}

/// Completed, contributed client-visible output, never a streaming prefix.
#[derive(Clone, Debug)]
pub(crate) struct FinalizedAssistantOutput {
    pub(crate) item_id: String,
    pub(crate) phase: Option<MessagePhase>,
    pub(crate) text: String,
}

pub(crate) async fn finalize_non_tool_response_item(
    sess: &Session,
    contributor_policy: TurnItemContributorPolicy<'_>,
    item: &ResponseItem,
    plan_mode: bool,
) -> Option<FinalizedTurnItem> {
    let turn_item =
        handle_non_tool_response_item(sess, contributor_policy, item, plan_mode).await?;
    let mut assistant_output = None;
    let (last_agent_message, defers_mailbox_delivery_to_next_turn) = match &turn_item {
        TurnItem::AgentMessage(agent_message) => {
            let combined = agent_message
                .content
                .iter()
                .map(|entry| match entry {
                    codex_protocol::items::AgentMessageContent::Text { text } => text.as_str(),
                })
                .collect::<String>();
            assistant_output = Some(FinalizedAssistantOutput {
                item_id: agent_message.id.clone(),
                phase: agent_message.phase.clone(),
                text: combined.clone(),
            });
            let last_agent_message = if combined.trim().is_empty() {
                None
            } else {
                Some(combined)
            };
            let defers_mailbox_delivery_to_next_turn =
                matches!(agent_message.phase, Some(MessagePhase::FinalAnswer))
                    || (agent_message.phase.is_none() && last_agent_message.is_some());
            (last_agent_message, defers_mailbox_delivery_to_next_turn)
        }
        _ => (None, false),
    };
    Some(FinalizedTurnItem {
        turn_item,
        facts: FinalizedTurnItemFacts {
            last_agent_message,
            assistant_output,
            defers_mailbox_delivery_to_next_turn,
        },
    })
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
    let plan_mode = ctx.turn_context.collaboration_mode.mode == ModeKind::Plan;
    ctx.response_item_recorder
        .normalize_call_id(&ctx.sess, &mut item)
        .await;

    match ToolRouter::build_tool_call(&item) {
        // The model emitted a tool call; admit it, persist it, and queue the tool execution.
        Ok(Some(call)) => {
            ctx.tool_runtime
                .ensure_execution_allowed()
                .map_err(|error| CodexErr::Fatal(error.to_string()))?;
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
                |cwd| cwd.to_path_buf(),
            );
            let (admission, read_only) =
                crate::tool_history::classify_workspace_tool_call_at_admission(
                    call.tool_name.name.to_string(),
                    call.payload.clone(),
                    analysis_cwd,
                    native_analysis_cwd.is_some(),
                )
                .await
                .map_err(|error| {
                    CodexErr::Fatal(format!("workspace admission analysis failed: {error}"))
                })?;
            output.eager_read_eligible = ctx.tool_runtime.take_eager_read_eligibility_with_proof(
                &call,
                &mut next_earlier_tool_calls_eligible,
                read_only,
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
            let session = Arc::clone(&ctx.sess);
            let authoring_epoch = session.input_queue.incorporated_user_intent_epoch();
            // Cooperative waits and Code Mode already yield on steering.
            // Other direct tools must enter their supervised cancellation path
            // rather than holding the model behind a long-running operation.
            let yields_on_steering = tool_runtime.tool_yields_on_steering(&call.tool_name);
            // Call history is the admission boundary, including hooks and tools
            // whose apparent read-only payload can still invoke effectful work.
            let completion = async move {
                persistence_barrier.await.map_err(CodexErr::Fatal)?;
                let execution = tool_runtime.handle_model_tool_call_with_admission(
                    call,
                    cancellation_token.clone(),
                    future_timing,
                    Some((admission, read_only)),
                );
                tokio::pin!(execution);
                if yields_on_steering {
                    return execution.await;
                }
                tokio::select! {
                    biased;
                    _ = session.input_queue.wait_for_user_intent_change(authoring_epoch) => {
                        cancellation_token.cancel();
                        // Preserve completed results and required effect/commit
                        // cleanup receipts before relaying the tool output.
                        execution.await
                    }
                    result = &mut execution => result,
                }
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
                plan_mode,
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
                        // A done-only image still needs a start, but its result and
                        // terminal status belong only to the completion.
                        let synthetic_start;
                        let started_item = match &finalized_turn_item.turn_item {
                            TurnItem::ImageGeneration(image) => {
                                synthetic_start = TurnItem::ImageGeneration(ImageGenerationItem {
                                    id: image.id.clone(),
                                    status: "in_progress".to_string(),
                                    revised_prompt: None,
                                    result: None,
                                    error: None,
                                    saved_path: None,
                                    provider_usage: None,
                                });
                                &synthetic_start
                            }
                            TurnItem::WebSearch(search) if search.status.is_some() => {
                                // This start was synthesized from a done event, not
                                // a provider observation of the search in progress.
                                let mut search = search.clone();
                                search.status = None;
                                synthetic_start = TurnItem::WebSearch(search);
                                &synthetic_start
                            }
                            item => item,
                        };
                        ctx.sess
                            .emit_turn_item_started(&ctx.turn_context, started_item)
                            .await;
                        // S1: this item never streamed live, either because a turn-item
                        // contributor may rewrite assistant text or because the provider sent no
                        // `OutputItemAdded`. Replay the finalized text as a delta so a client
                        // still observes started -> delta -> completed, and so the deltas it sees
                        // agree with the contributed item rather than the pre-contribution text.
                        emit_finalized_assistant_text_replay(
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
                &crate::FunctionCallError::RespondToModel(message),
            );
            let response = ResponseInputItem::ToolSearchOutput {
                call_id,
                status: "incomplete".to_string(),
                execution: "client".to_string(),
                tools: Vec::new(),
                omitted_result_count: None,
            };
            // A malformed tool item is deferred and closes the eager prefix for
            // every later call in this model response.
            *earlier_tool_calls_eligible = false;
            let following_items = response_input_to_response_item(&response)
                .into_iter()
                .chain(std::iter::once(failure_detail))
                .collect();
            drop(
                ctx.response_item_recorder
                    .enqueue(
                        Arc::clone(&ctx.sess),
                        Arc::clone(&ctx.turn_context),
                        item,
                        following_items,
                        None,
                    )
                    .await,
            );

            output.needs_follow_up = true;
        }
    }

    Ok(output)
}

pub(crate) async fn handle_non_tool_response_item(
    sess: &Session,
    contributor_policy: TurnItemContributorPolicy<'_>,
    item: &ResponseItem,
    plan_mode: bool,
) -> Option<TurnItem> {
    let item_type = match item {
        ResponseItem::AdditionalTools { .. } => "additional_tools",
        ResponseItem::Message { .. } => "message",
        ResponseItem::AgentMessage { .. } => "agent_message",
        ResponseItem::Reasoning { .. } => "reasoning",
        ResponseItem::LocalShellCall { .. } => "local_shell_call",
        ResponseItem::FunctionCall { .. } => "function_call",
        ResponseItem::ToolSearchCall { .. } => "tool_search_call",
        ResponseItem::FunctionCallOutput { .. } => "function_call_output",
        ResponseItem::CustomToolCall { .. } => "custom_tool_call",
        ResponseItem::CustomToolCallOutput { .. } => "custom_tool_call_output",
        ResponseItem::ToolSearchOutput { .. } => "tool_search_output",
        ResponseItem::WebSearchCall { .. } => "web_search_call",
        ResponseItem::ImageGenerationCall { .. } => "image_generation_call",
        ResponseItem::Compaction { .. } => "compaction",
        ResponseItem::ConfigurationUpdate { .. } => "configuration_update",
        ResponseItem::CompactionTrigger { .. } => "compaction_trigger",
        ResponseItem::ContextCompaction { .. } => "context_compaction",
        ResponseItem::Other => "other",
    };
    debug!(
        item_type,
        item_id = item.id().map(ResponseItemId::as_str),
        "Output item"
    );

    match item {
        ResponseItem::Message { .. }
        | ResponseItem::Reasoning { .. }
        | ResponseItem::WebSearchCall { .. }
        | ResponseItem::ImageGenerationCall { .. } => {
            let mut turn_item = parse_turn_item(item)?;
            finalize_turn_item(sess, contributor_policy, &mut turn_item, plan_mode).await;
            Some(turn_item)
        }
        ResponseItem::FunctionCallOutput { .. }
        | ResponseItem::CustomToolCallOutput { .. }
        | ResponseItem::ToolSearchOutput { .. } => {
            debug!("unexpected tool output from stream");
            None
        }
        _ => None,
    }
}

/// Emits the finalized assistant text of an item that was never streamed live.
///
/// Clients treat assistant text as an incremental stream. An item that produced no deltas
/// would otherwise appear only at completion, so replay its finalized text as one delta
/// between the started and completed events. Items with no visible text emit nothing.
pub(crate) async fn emit_finalized_assistant_text_replay(
    sess: &Session,
    turn_context: &TurnContext,
    turn_item: &TurnItem,
) {
    let TurnItem::AgentMessage(agent_message) = turn_item else {
        return;
    };
    let text = agent_message
        .content
        .iter()
        .map(|content| match content {
            codex_protocol::items::AgentMessageContent::Text { text } => text.as_str(),
        })
        .collect::<String>();
    if text.is_empty() {
        return;
    }
    sess.send_event(
        turn_context,
        codex_protocol::protocol::EventMsg::AgentMessageContentDelta(
            codex_protocol::protocol::AgentMessageContentDeltaEvent {
                thread_id: sess.thread_id.to_string(),
                turn_id: turn_context.sub_id.clone(),
                item_id: turn_item.id(),
                delta: text,
            },
        ),
    )
    .await;
}

pub(crate) async fn finalize_turn_item(
    sess: &Session,
    contributor_policy: TurnItemContributorPolicy<'_>,
    turn_item: &mut TurnItem,
    plan_mode: bool,
) {
    if let TurnItemContributorPolicy::Run(turn_store) = contributor_policy {
        apply_turn_item_contributors(sess, turn_store, turn_item).await;
    }
    if let TurnItem::AgentMessage(agent_message) = &mut *turn_item {
        let combined = agent_message
            .content
            .iter()
            .map(|entry| match entry {
                codex_protocol::items::AgentMessageContent::Text { text } => text.as_str(),
            })
            .collect::<String>();
        let stripped = strip_hidden_assistant_markup(combined, plan_mode);
        agent_message.content =
            vec![codex_protocol::items::AgentMessageContent::Text { text: stripped }];
    }
}

pub(crate) fn last_assistant_message_from_item(
    item: &ResponseItem,
    plan_mode: bool,
) -> Option<String> {
    if let Some(combined) = raw_assistant_output_text_from_item(item) {
        if combined.is_empty() {
            return None;
        }
        let stripped = strip_hidden_assistant_markup(combined, plan_mode);
        if stripped.trim().is_empty() {
            return None;
        }
        return Some(stripped);
    }
    None
}

fn completed_item_defers_mailbox_delivery_to_next_turn(
    item: &ResponseItem,
    plan_mode: bool,
) -> bool {
    match item {
        ResponseItem::Message { role, phase, .. } => {
            if role != "assistant" {
                return false;
            }
            // An explicit final closes mailbox delivery even without visible text.
            // Untagged providers retain the nonempty-text fallback.
            matches!(phase, Some(MessagePhase::FinalAnswer))
                || (phase.is_none()
                    && last_assistant_message_from_item(item, plan_mode).is_some())
        }
        _ => false,
    }
}

pub(crate) fn response_input_to_response_item(input: &ResponseInputItem) -> Option<ResponseItem> {
    match input {
        ResponseInputItem::FunctionCallOutput { call_id, output } => {
            Some(ResponseItem::FunctionCallOutput {
                id: None,
                call_id: call_id.clone(),
                output: output.clone(),
                internal_chat_message_metadata_passthrough: None,
            })
        }
        ResponseInputItem::CustomToolCallOutput {
            call_id,
            name,
            output,
        } => Some(ResponseItem::CustomToolCallOutput {
            id: None,
            call_id: call_id.clone(),
            name: name.clone(),
            output: output.clone(),
            internal_chat_message_metadata_passthrough: None,
        }),
        ResponseInputItem::McpToolCallOutput { call_id, output } => {
            let output = output.as_function_call_output_payload();
            Some(ResponseItem::FunctionCallOutput {
                id: None,
                call_id: call_id.clone(),
                output,
                internal_chat_message_metadata_passthrough: None,
            })
        }
        ResponseInputItem::ToolSearchOutput {
            call_id,
            status,
            execution,
            tools,
            omitted_result_count,
        } => Some(ResponseItem::ToolSearchOutput {
            id: None,
            call_id: Some(call_id.clone()),
            status: status.clone(),
            execution: execution.clone(),
            tools: tools.clone(),
            omitted_result_count: *omitted_result_count,
            internal_chat_message_metadata_passthrough: None,
        }),
        _ => None,
    }
}
