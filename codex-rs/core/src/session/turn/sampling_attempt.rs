//! One physical sampling attempt, from admission through ordered stream settlement.

mod consumed_history;
mod context_baseline;
mod interruption_recovery;
mod restored_image_notice;
mod usage_accounting;

use consumed_history::acknowledge_consumed_history;
use context_baseline::commit_accepted_context_baseline;
use interruption_recovery::interruption_can_be_reconciled;
pub(super) use interruption_recovery::lost_response_can_be_followed;
use interruption_recovery::save_tool_checkpoint;
pub(super) use restored_image_notice::warn_earlier_images_omitted;
use usage_accounting::CompletedUsage;
use usage_accounting::SampledHistory;
use usage_accounting::account_completed_response;
use usage_accounting::account_failed_response;

use super::answer_delivery::final_message_candidate_from_output;
use super::answer_delivery::update_final_message_candidate;

use super::assistant_stream::StreamedItem;

use super::ordered_tool_delivery::drain_in_flight_with_buffer;
use crate::session::turn::sample_readiness::hold_sampling_readiness_for_ordered_prefix;
use crate::session::turn::sample_readiness::reconcile_turn_progress;
use super::ordered_tool_delivery::start_eager_tool_future;
use super::prepared_prompt::select_admitted_prompt;
use super::turn_diff::publish_turn_diff;

use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;

use codex_async_utils::OrCancelExt;
use codex_protocol::ResponseItemId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::MessagePhase;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::SafetyBufferingEvent;
use futures::future::BoxFuture;
use futures::prelude::*;
use futures::stream::FuturesOrdered;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use tracing::field;
use tracing::trace;
use tracing::trace_span;

use crate::client::ModelClientSession;
use crate::client_common::Prompt;
use crate::client_common::ResponseEvent;
use crate::responses_metadata::CodexResponsesMetadata;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::session::turn_execution::SamplingRequestSettledState;
use crate::session_startup_prewarm::claim_startup_prewarm;
use crate::state::SamplingAdmission;
use crate::output_item_completion::FinalizedAssistantOutput;
use crate::output_item_completion::HandleOutputCtx;
use crate::output_item_completion::InFlightToolResult;
use crate::output_item_completion::OrderedResponseItemRecorder;
use crate::output_item_completion::handle_output_item_done;
use crate::tool_history::ModelGenerationId;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::parallel::ToolCallRuntime;
use crate::turn_timing::TurnTimingGuard;
use crate::turn_timing::record_turn_ttft_metric;

use super::sampling_admission;
use crate::session::service_tier::service_tier_for_sampling;
use crate::tools::parallel::required_terminal::RequiredToolTerminal;
use futures::FutureExt;
use crate::session::turn::background_completions::BackgroundCommandCompletion;
use crate::session::response_diagnostics::publish_model_verification_once;
use crate::session::response_diagnostics::publish_provider_notices;
use crate::session::response_diagnostics::publish_safety_buffering;
use crate::session::response_diagnostics::warn_on_server_model_once;

#[derive(Default)]
pub(super) struct SamplingAttemptProgress {
    pub(super) output_started: bool,
    pub(super) accepted_output: bool,
    pub(super) accepted_client_tool: bool,
    pub(super) response_id: Option<String>,
    pub(super) response_started: bool,
    pub(super) provider_action_possible: bool,
    /// A message that may be the answer is streaming, or was received completely.
    answer_open: bool,
    answer_received: bool,
    /// The loss that the turn continues from with its settled tool results.
    pub(super) continued_after_interruption: Option<CodexErr>,
    pub(super) response_completed: bool,
    pub(super) retry_source: Option<codex_model_client::client_common::ResponseAttemptIdentity>,
}

impl SamplingAttemptProgress {
    pub(super) fn requires_authoritative_retry_input(&self) -> bool {
        self.accepted_output
    }

    /// Whether the user may already see part of an answer. An unknown phase can be one.
    fn answer_begun(&self) -> bool {
        self.answer_open || self.answer_received
    }

    fn observe_message(&mut self, event: &ResponseEvent) {
        match event {
            ResponseEvent::OutputItemAdded(ResponseItem::Message { phase, .. }) => {
                self.answer_open = *phase != Some(MessagePhase::Commentary);
            }
            ResponseEvent::OutputItemDone(ResponseItem::Message { phase, .. }) => {
                self.answer_open = false;
                self.answer_received |= *phase != Some(MessagePhase::Commentary);
            }
            _ => {}
        }
    }
}

#[derive(Debug)]
struct UnsettledSamplingRequestResult {
    needs_follow_up: bool,
    generation_cache_warm: bool,
    last_agent_message: Option<String>,
    assistant_output: Option<FinalizedAssistantOutput>,
    tool_result_continuation: bool,
    server_end_turn_false: bool,
}

impl UnsettledSamplingRequestResult {
    fn continuation(tool_result_continuation: bool) -> Self {
        Self {
            needs_follow_up: true,
            generation_cache_warm: false,
            last_agent_message: None,
            assistant_output: None,
            tool_result_continuation,
            server_end_turn_false: false,
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn try_run_sampling_request<'a>(
    tool_runtime: ToolCallRuntime,
    sess: Arc<Session>,
    turn_context: Arc<TurnContext>,
    client_session: &'a mut ModelClientSession,
    responses_metadata: &'a CodexResponsesMetadata,
    turn_diff_tracker: SharedTurnDiffTracker,
    prompt: &'a Prompt,
    generation_id: &'a ModelGenerationId,
    prepared_history: crate::context_manager::SamplingHistoryExtent,
    omitted_restored_user_images: bool,
    preparation_timing_guard: &'a mut Option<TurnTimingGuard>,
    pending_tool_manifest: Arc<Mutex<Option<codex_protocol::protocol::ToolManifestItem>>>,
    authoring_epoch: u64,
    cancellation_token: CancellationToken,
    accepted_tool_items: &'a mut HashMap<ResponseItemId, ResponseItem>,
    allow_interruption_continuation: bool,
    attempt_progress: &'a mut SamplingAttemptProgress,
) -> impl std::future::Future<Output = CodexResult<SamplingRequestResult>> + 'a {
    Box::pin(async move {
        let mut sampled_history = SampledHistory::capture(&sess, prepared_history).await;
        let mut active_without_pending_passes = 0_u8;
        let next_sample_reason =
            hold_sampling_readiness_for_ordered_prefix(reconcile_turn_progress(
                &turn_context.turn_timing_state,
                0,
                &mut active_without_pending_passes,
            ));
        turn_context
            .turn_timing_state
            .record_next_sample_block_reason_async(next_sample_reason).await;
        trace!(target: "codex_core::session::turn", ?next_sample_reason, "sampling admission reconciliation");
        if !sess.has_reference_context_item().await {
            client_session.invalidate_incremental_history(
                "realized context baseline is unknown before sampling",
            );
        }
        let terminal = sampling_admission::precheck(
            &sess,
            &turn_context,
            &mut active_without_pending_passes,
        )
        .await?;
        let (read_prompt, admitted_tokens) =
            select_admitted_prompt(&sess, &turn_context, prompt, &cancellation_token).await?;
        let prompt = read_prompt.as_ref().unwrap_or(prompt);
        if omitted_restored_user_images {
            warn_earlier_images_omitted(&sess, &turn_context).await;
        }
        let request_effort = sess.request_reasoning_effort(&turn_context).await;
        let service_tier = service_tier_for_sampling(&sess, &turn_context).await;
        let sampling_timing_guard = turn_context.turn_timing_state.begin_sampling();
        client_session.set_turn_timing(Arc::clone(&turn_context.turn_timing_state));
        client_session.set_startup_timing(Arc::clone(&sess.startup_timing));
        claim_startup_prewarm(&sess, &turn_context, preparation_timing_guard, &cancellation_token).await?;
        let model_request_timing_guard = turn_context.turn_timing_state.begin_model_request_wait();
        drop(preparation_timing_guard.take());
        let (attempt_prepared, bound_context_attempts) = sampling_admission::prepare_callback(
            Arc::clone(&sess),
            Arc::clone(&turn_context),
            request_effort.clone(),
            cancellation_token.clone(),
            Arc::clone(&terminal),
            &pending_tool_manifest,
        )
        .await;
        // In-memory history already contains the accepted ordered mutations.
        // Surface writer failures here; terminalization owns the durability barrier.
        sess.ensure_tool_history_persistence().await?;
        let steering = sess.input_queue.wait_for_user_intent_change(authoring_epoch);
        tokio::pin!(steering);
        let mut was_steered = false;
        let stream_open = {
            let request = Box::pin(client_session.stream_with_attempt_prepared(
                prompt,
                &turn_context.model_info,
                &turn_context.session_telemetry,
                request_effort.clone(),
                turn_context.reasoning_summary,
                service_tier,
                responses_metadata,
                Some(attempt_prepared),
            ))
            .instrument(trace_span!(target: "codex_core::session::turn", "stream_request"))
            .or_cancel(&cancellation_token);
            tokio::pin!(request);
            tokio::select! {
                biased;
                _ = &mut steering => {
                    was_steered = true;
                    None
                }
                result = &mut request => Some(result?),
            }
        };
        let mut stream = match stream_open {
            Some(Ok(stream)) => Some(stream),
            Some(Err(err)) => {
                attempt_progress.retry_source = client_session.take_stream_retry_source();
                return Err(err);
            }
            None => None,
        };
        let mut stream_retry_source = client_session.take_stream_retry_source();
        let mut stream_failure_source = None;
        let mut reconcile_interruption = false;
        let mut interruption_tool_identities_known = true;
        drop(model_request_timing_guard);
        let attempt_identity = stream
            .as_ref()
            .and_then(|stream| stream.attempt_identity().cloned());
        sess.bind_rate_limit_account(&turn_context, client_session.dispatched_account().cloned())
            .await;
        let mut in_flight: FuturesOrdered<BoxFuture<'static, InFlightToolResult>> =
            FuturesOrdered::new();
        let mut completed_in_flight = VecDeque::new();
        let response_item_recorder = OrderedResponseItemRecorder::new(attempt_identity.clone());
        let mut earlier_tool_calls_eligible = true;
        let mut needs_follow_up = false;
        let mut tool_result_continuation = false;
        let mut server_end_turn_false = false;
        let mut last_agent_message: Option<String> = None;
        let mut assistant_output = None;
        let mut final_message_candidate = None;
        let mut should_emit_turn_diff = false;
        let mut should_emit_token_count = false;
        let mut completed_sampling_usage = None;
        let mut last_safety_buffering = None;
        let reasoning_effort = request_effort
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| "default".to_string());
        let mut streamed = StreamedItem::new();
        let waiting_tool_cancellation_token = cancellation_token.child_token();
        let receiving_span = trace_span!(target: "codex_core::session::turn", "receiving_stream");
        let mut model_stream_processing_handoff: Option<TurnTimingGuard> = None;
        let mut outcome: CodexResult<UnsettledSamplingRequestResult> = loop {
            let Some(stream) = stream.as_mut() else {
                break Ok(UnsettledSamplingRequestResult::continuation(
                    tool_result_continuation,
                ));
            };
            let handle_responses = trace_span!(target: "codex_core::session::turn",
                parent: &receiving_span,
                "handle_responses",
                otel.name = field::Empty,
                tool_name = field::Empty,
                from = field::Empty,
                codex.request.reasoning_effort = %reasoning_effort,
                gen_ai.usage.input_tokens = field::Empty,
                gen_ai.usage.cache_read.input_tokens = field::Empty,
                gen_ai.usage.output_tokens = field::Empty,
                codex.usage.reasoning_output_tokens = field::Empty,
                codex.usage.total_tokens = field::Empty,
            );

            let model_stream_wait_timing_guard =
                turn_context.turn_timing_state.begin_model_stream_wait();
            // Close the previous event's processing only after this wait opens. A gap
            // between the two guards records an orchestration interval for every
            // streamed event, which fills the exact activity timeline within minutes.
            drop(model_stream_processing_handoff.take());
            let stream_event = tokio::select! {
                biased;
                _ = &mut steering => {
                    was_steered = true;
                    break Ok(UnsettledSamplingRequestResult::continuation(
                        tool_result_continuation,
                    ));
                }
                Some(completion) = in_flight.next(), if !in_flight.is_empty() => {
                    drop(model_stream_wait_timing_guard);
                    // Poll eager work while the provider is still streaming, but
                    // defer model-visible delivery until the response has closed.
                    // FuturesOrdered makes this buffer provider-call ordered.
                    completed_in_flight.push_back(completion);
                    continue;
                }
                event = stream
                    .next()
                    .instrument(trace_span!(target: "codex_core::session::turn", parent: &handle_responses, "receiving"))
                    .or_cancel(&cancellation_token) => event,
            };
            let event = match stream_event {
                Ok(event) => event,
                Err(codex_async_utils::CancelErr::Cancelled) => break Err(CodexErr::TurnAborted),
            };

            let event = match event {
                Some(Ok(event)) => event,
                Some(Err(err)) => {
                    drop(model_stream_wait_timing_guard);
                    if let Err(accounting_error) = account_failed_response(
                        &sess, &turn_context, &err, attempt_identity.as_ref(), &mut sampled_history, admitted_tokens,
                    ).await
                    {
                        break Err(accounting_error);
                    }
                    // Decide from the original transport outcome, before losing the
                    // distinction between a provider terminal and a connection loss.
                    reconcile_interruption = interruption_can_be_reconciled(
                        allow_interruption_continuation,
                        interruption_tool_identities_known,
                        attempt_progress,
                        client_session,
                        &err,
                    );
                    stream_failure_source = stream_retry_source.take();
                    // A failed provider terminal is not an unknown transport outcome.
                    // Retain the non-replayable envelope even if its underlying error
                    // would be retryable before dispatch. Retire the socket as before.
                    // A capacity refusal without output or usage did no work to repeat.
                    if let CodexErr::TerminalResponse { source, .. } = &err
                        && source.is_retryable()
                        && !source.is_overload_refusal()
                    {
                        client_session.replace_websocket_for_recovery();
                        break Err(err);
                    }
                    break Err(err.into_response_error());
                }
                None => {
                    stream_failure_source = stream_retry_source.take();
                    break Err(CodexErr::Stream(
                        codex_protocol::error::STREAM_CLOSED_BEFORE_COMPLETION.into(),
                        None,
                    ));
                }
            };

            // Open processing before closing the wait, for the same reason.
            model_stream_processing_handoff = turn_context
                .turn_timing_state
                .begin_model_stream_processing(&event);
            drop(model_stream_wait_timing_guard);
            sess.services
                .session_telemetry
                .record_responses(&handle_responses, &event);
            record_turn_ttft_metric(&turn_context, &event);

            // Leave the candidate staged for a retry until the provider accepts it.
            if !attempt_progress.response_started && event.confirms_request_acceptance() {
                attempt_progress.response_started = true;
                sampled_history.accept(&sess);
                if let Err(err) = commit_accepted_context_baseline(
                    attempt_identity.as_ref(),
                    &bound_context_attempts,
                    &sess,
                    client_session,
                )
                .await
                {
                    break Err(err);
                }
            }
            // Track partial items separately from output committed below.
            if !attempt_progress.output_started && event.advances_model_response() {
                attempt_progress.output_started = true;
            }
            attempt_progress.observe_message(&event);
            // A done item need not be preceded by an added item. Neither a
            // local checkpoint nor missing final usage settles a remote effect.
            if let ResponseEvent::OutputItemAdded(item) | ResponseEvent::OutputItemDone(item) = &event
                && !matches!(item, ResponseItem::Reasoning { .. } | ResponseItem::Message { .. }
                    | ResponseItem::AgentMessage { .. })
                && !item.is_client_tool_call()
            {
                attempt_progress.provider_action_possible = true;
            }
            match event {
                ResponseEvent::Created { response_id } => {
                    attempt_progress.response_id = response_id;
                }
                ResponseEvent::OutputItemDone(mut item) => {
                    // A call ID alone is not replay evidence: a new provider
                    // response can reuse it, and the recorder remaps collisions.
                    let provider_item_id = item.id().filter(|id| !id.is_empty());
                    if let Some(accepted) = provider_item_id.and_then(|id| accepted_tool_items.get(id)) {
                        if accepted == &item {
                            continue;
                        }
                        break Err(CodexErr::Fatal(
                            "provider reused an accepted tool item ID with different content".into(),
                        ));
                    }
                    let accepted_tool_candidate = provider_item_id
                        .filter(|_| item.is_client_tool_call())
                        .map(|id| (id.clone(), item.clone()));
                    let previously_streamed_item = streamed.finish(&mut item);
                    let mut ctx = HandleOutputCtx {
                        sess: sess.clone(),
                        turn_context: turn_context.clone(),
                        tool_runtime: tool_runtime.clone(),
                        cancellation_token: cancellation_token.child_token(),
                        waiting_tool_cancellation_token: waiting_tool_cancellation_token.clone(),
                        response_item_recorder: response_item_recorder.clone(),
                    };

                    let output_result = match Box::pin(handle_output_item_done(
                        &mut ctx,
                        item,
                        previously_streamed_item,
                        &mut earlier_tool_calls_eligible,
                    ))
                    .instrument(handle_responses)
                    .await
                    {
                        Ok(output_result) => output_result,
                        Err(err) => break Err(err),
                    };
                    // An ignored replay or a terminal-only refusal did not append
                    // history. Only handled output invalidates the request snapshot.
                    attempt_progress.accepted_output = true;
                    if let Some(tool_future) = output_result.tool_future {
                        attempt_progress.accepted_client_tool = true;
                        interruption_tool_identities_known &= accepted_tool_candidate.is_some();
                        if let Some((id, item)) = accepted_tool_candidate {
                            accepted_tool_items.insert(id, item);
                        }
                        // Poll every accepted call while the response is streaming. The
                        // runtime still owns repository gates, approvals and cancellation;
                        // FuturesOrdered preserves provider order when relaying results.
                        if output_result.eager_read_eligible {
                            in_flight.push_back(start_eager_tool_future(tool_future));
                        } else {
                            in_flight.push_back(tool_future.into_future().boxed());
                        }
                    }
                    if let Some(agent_message) = output_result.last_agent_message {
                        last_agent_message = Some(agent_message);
                    }
                    if let Some(output) = output_result.assistant_output {
                        if let Some(candidate) = final_message_candidate_from_output(output.clone())
                        {
                            update_final_message_candidate(&mut final_message_candidate, candidate);
                        }
                        assistant_output = Some(output);
                    }
                    needs_follow_up |= output_result.needs_follow_up;
                    tool_result_continuation |= output_result.needs_follow_up;
                }
                ResponseEvent::OutputItemAdded(item) => {
                    // A replay still has to finalize and match before it can be ignored.
                    if item.id().is_some_and(|id| accepted_tool_items.contains_key(id)) {
                        continue;
                    }
                    streamed.start(&sess, &turn_context, item).await;
                }
                ResponseEvent::ServerModel(server_model) => {
                    warn_on_server_model_once(&sess, &turn_context, server_model, attempt_identity.as_ref())
                        .await;
                }
                ResponseEvent::ModelVerifications(verifications) => {
                    publish_model_verification_once(
                        &sess, &turn_context, verifications, attempt_identity.as_ref(),
                    )
                    .await;
                }
                ResponseEvent::TurnModerationMetadata(metadata) => {
                    sess.emit_turn_moderation_metadata(&turn_context, metadata)
                        .await;
                }
                ResponseEvent::SafetyBuffering(buffering) => {
                    let update = SafetyBufferingEvent {
                        model: turn_context.model_info.slug.clone(),
                        use_cases: buffering.use_cases,
                        reasons: buffering.reasons,
                        show_buffering_ui: buffering.show_buffering_ui,
                        faster_model: buffering.faster_model,
                    };
                    publish_safety_buffering(
                        &sess, &turn_context, update, &mut last_safety_buffering, attempt_identity.as_ref(),
                    )
                    .await;
                }
                ResponseEvent::ServerReasoningIncluded(_) => {}
                ResponseEvent::RateLimits(snapshot, source) => {
                    // Publish each keyed family before another update selects a different bucket.
                    publish_provider_notices(&sess, &turn_context, snapshot, source, client_session.quota_context()).await;
                }
                ResponseEvent::Completed {
                    response_id,
                    token_usage,
                    end_turn,
                    ..
                } => {
                    attempt_progress.response_completed = true;
                    if let Some(identity) = attempt_identity.as_ref() {
                        turn_context.extension_data.insert(identity.clone());
                        turn_context
                            .turn_timing_state
                            .record_model_response_id(&identity.physical_attempt_id, &response_id);
                    }
                    acknowledge_consumed_history(&sess, &turn_context, client_session, generation_id).await;
                    let budget_result = match account_completed_response(
                        &sess,
                        &turn_context,
                        client_session,
                        prompt,
                        generation_id,
                        sampled_history,
                        admitted_tokens,
                        token_usage.as_ref(),
                        attempt_identity.as_ref(),
                        &response_item_recorder,
                        &cancellation_token,
                    )
                    .await
                    {
                        CompletedUsage::Recorded { budget_result } => budget_result,
                        CompletedUsage::HistoryUnpublished(error) => break Err(error),
                    };
                    should_emit_token_count = true;
                    completed_sampling_usage = token_usage;
                    should_emit_turn_diff = true;
                    if let Err(err) = budget_result {
                        break Err(err);
                    }
                    if let Some(false) = end_turn {
                        needs_follow_up = true;
                        server_end_turn_false = true;
                    }
                    let generation_cache_warm = completed_sampling_usage
                        .as_ref()
                        .and_then(|usage| {
                            Some((usage.known_cached_input()?, usage.known_non_cached_input()?))
                        })
                        .is_some_and(|(cached, uncached)| cached > 0 && cached >= uncached);
                    break Ok(UnsettledSamplingRequestResult {
                        needs_follow_up,
                        generation_cache_warm,
                        last_agent_message,
                        assistant_output,
                        tool_result_continuation,
                        server_end_turn_false,
                    });
                }
                ResponseEvent::OutputTextDelta(delta) => {
                    streamed.stream_text(&sess, &turn_context, delta).await;
                }
                ResponseEvent::ToolCallInputDelta { .. } => {}
                ResponseEvent::ReasoningSummaryDelta {
                    delta,
                    summary_index,
                } => {
                    streamed.stream_reasoning_summary(&sess, &turn_context, delta, summary_index).await;
                }
                ResponseEvent::ReasoningSummaryPartAdded { summary_index } => {
                    streamed.start_reasoning_summary_part(&sess, &turn_context, summary_index).await;
                }
                ResponseEvent::ReasoningSummaryDone { .. } => {}
                ResponseEvent::ReasoningContentDelta {
                    delta,
                    content_index,
                } => {
                    streamed.stream_raw_reasoning(&sess, &turn_context, delta, content_index).await;
                }
            }
        };
        // Dropping the stream cancels its mapper. Retire a socket that may still
        // own that response, but keep completed ancestry on a pre-dispatch steer.
        drop(stream);
        if outcome.is_err() || was_steered {
            waiting_tool_cancellation_token.cancel();
        }
        if was_steered {
            // A staged context baseline stays staged, as after any attempt that
            // ended before its first event: its items are already in history
            // and the replay re-binds it. Clearing it made the replay append
            // the full startup context a second time.
            client_session.interrupt_response_for_steering();
            final_message_candidate = None;
        }
        drop(model_stream_processing_handoff);
        drop(sampling_timing_guard);

        streamed.close_unfinished(&sess, &turn_context, was_steered, outcome.as_ref().err()).await;
        // Join ordered response recording before publishing tool outputs. Execution
        // already overlaps the stream and does not wait for this response-wide flush.
        if let Err(error) = response_item_recorder.flush().await {
            // Execution may already have started, but outputs must not be relayed
            // without their recorded call prefix. Cancel remaining owned work.
            cancellation_token.cancel();
            return Err(error);
        }

        let tool_blocking_timing_guard = if in_flight.is_empty() && completed_in_flight.is_empty() {
            None
        } else {
            Some(turn_context.turn_timing_state.begin_tool_blocking())
        };
        let required_tool_terminal = drain_in_flight_with_buffer(
            &mut completed_in_flight,
            &mut in_flight,
            sess.clone(),
            turn_context.clone(),
            &terminal,
            reconcile_interruption,
        )
        .await;
        drop(tool_blocking_timing_guard);
        let (required_tool_terminal, background_completions, settled_interruption_checkpoint) =
            required_tool_terminal?;

        // Settle the coordinator captured at admission, never a successor.
        // The decision lock pairs the accepted interruption with its generation.
        if let SamplingAdmission::Fenced(generation) = terminal.sampling_admission() {
            if let Err(err) = sess.flush_rollout().await {
                let _ = terminal.mark_interrupt_persistence_failed(&generation);
                return Err(CodexErr::Fatal(format!(
                    "failed to durably flush interrupted request_user_input output: {err}"
                )));
            }
            // A stale resolution cannot release a newer fence. Either way this attempt stops.
            let _ = terminal.mark_interrupt_output_durable(&generation);
            return Err(CodexErr::TurnAborted);
        }

        // A tool result guarantees another request in this turn. A later assistant
        // item in the same response must not defer already queued mailbox input.
        if tool_result_continuation && required_tool_terminal.is_none() {
            sess.input_queue
                .accept_mailbox_delivery_for_current_turn(&sess.active_turn, &turn_context.sub_id)
                .await;
        }

        if should_emit_token_count {
            // A tool call such as request_user_input can intentionally pause the turn. Emit token
            // counts only after pending tools resolve so clients do not see progress events while the
            // turn is waiting on the user. This also needs to happen before returning cancellation so
            // token usage already recorded from the completed response is still persisted.
            sess.send_token_count_with_attempt(
                &turn_context,
                attempt_identity.as_ref().zip(completed_sampling_usage.as_ref()),
            )
            .await;
        }

        if cancellation_token.is_cancelled() {
            return Err(CodexErr::TurnAborted);
        }

        if reconcile_interruption
            && tool_result_continuation
            && settled_interruption_checkpoint
            && required_tool_terminal.is_none()
            && turn_context.post_tool_stop_reason.get().is_none()
            && save_tool_checkpoint(&sess, &turn_context, client_session, &cancellation_token).await?
        {
            // The provider did not complete this response. Don't treat its
            // streamed draft as a turn result or acknowledge consumption.
            final_message_candidate = None;
            should_emit_turn_diff = true;
            attempt_progress.continued_after_interruption =
                std::mem::replace(&mut outcome, Ok(UnsettledSamplingRequestResult::continuation(true))).err();
        }

        let settled_state = {
            let tracker = turn_diff_tracker.lock().await;
            SamplingRequestSettledState {
                mutation_revision: tracker.current_mutation_revision(),
                attributed_mutation_revision: tracker.attributed_mutation_revision(),
                command_mutation_intent_revision: tracker.command_mutation_intent_revision(),
                tool_exposure_revision: turn_context.deferred_tool_activation_revision(),
            }
        };
        let outcome = outcome.map(|result| SamplingRequestResult {
            provider_context_observed: attempt_progress.response_completed
                || attempt_progress.continued_after_interruption.is_some(),
            needs_follow_up: result.needs_follow_up,
            generation_cache_warm: result.generation_cache_warm,
            last_agent_message: result.last_agent_message,
            assistant_output: result.assistant_output,
            final_message_candidate: final_message_candidate.map(|mut candidate| {
                candidate.completion_attempt_id =
                    format!("{}:{}", generation_id.turn_id, generation_id.ordinal);
                turn_context.turn_timing_state.record_final_candidate(
                    &candidate.completion_attempt_id, &candidate.item_id);
                candidate
            }),
            settled_state,
            tool_result_continuation: result.tool_result_continuation,
            server_end_turn_false: result.server_end_turn_false,
            required_tool_terminal,
            background_completions,
        });

        if should_emit_turn_diff {
            publish_turn_diff(&sess, &turn_context, &turn_diff_tracker).await;
        }

        // A later local failure returned above must not inherit this stream's source.
        attempt_progress.retry_source = stream_failure_source;
        outcome
    })
}

#[derive(Debug)]
pub(super) struct SamplingRequestResult {
    pub(super) provider_context_observed: bool,
    pub(super) needs_follow_up: bool,
    pub(super) generation_cache_warm: bool,
    pub(super) last_agent_message: Option<String>,
    pub(super) assistant_output: Option<FinalizedAssistantOutput>,
    pub(super) final_message_candidate: Option<codex_protocol::protocol::AcceptedFinalMessage>,
    pub(super) settled_state: SamplingRequestSettledState,
    pub(super) tool_result_continuation: bool,
    pub(super) server_end_turn_false: bool,
    pub(super) required_tool_terminal: Option<RequiredToolTerminal>,
    pub(super) background_completions: Vec<BackgroundCommandCompletion>,
}
