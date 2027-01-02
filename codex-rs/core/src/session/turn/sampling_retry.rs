//! Owns repeating one logical sampling request until an attempt settles it.

mod interruption;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

use codex_async_utils::OrCancelExt;
use codex_protocol::ResponseItemId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::BaseInstructions;
use codex_protocol::models::ResponseItem;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use tracing::trace_span;

use crate::client::ModelClientSession;
use crate::client_common::Prompt;
use crate::context::world_state::WorldState;
use crate::context_manager::PreparedPromptInput;
use crate::responses_metadata::CodexResponsesMetadata;
use crate::responses_retry::AccountChangeWait;
use crate::responses_retry::ResponsesRecoveryWait;
use crate::responses_retry::ResponsesStreamRequest;
use crate::responses_retry::ResponsesStreamRetryState;
use crate::responses_retry::handle_retryable_response_stream_error;
use crate::responses_retry::response_stream_failure;
use crate::responses_retry::wait_for_account_change;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_execution::GenerationRequestDisposition;
use crate::session::turn_execution::SamplingRequestSignalCollector;
use crate::tool_history::ModelGenerationId;
use crate::tools::ToolRouter;
use crate::tools::context::SharedTurnDiffTracker;
use crate::tools::parallel::ToolCallRuntime;
use crate::turn_timing::ContinuationCause;
use crate::turn_timing::TurnLocalPhase;
use crate::turn_timing::TurnTimingGuard;

use super::SamplingRequestResult;
use super::prepare_sampling_prompt_for_client;
use super::request_context::record_tool_search_sources;
use super::request_scaffold::build_projected_prompt_from_scaffold;
use super::sampling_attempt::SamplingAttemptProgress;
use super::sampling_attempt::lost_response_can_be_followed;
use super::sampling_attempt::try_run_sampling_request;
use super::tool_surface::built_tools;
use super::tool_surface::choose_request_router;
use super::tool_surface::router_stays_valid;

fn enforce_terminal_prompt_contract(
    prompt: &mut Prompt,
    terminal_completion_only: bool,
    provider_enforced: bool,
) {
    // Dispatch also rejects unexpected calls; do not rewrite the cached schema
    // prefix or parallel-call setting just to request a final answer.
    prompt.tool_calls_disabled = terminal_completion_only;
    // `tool_choice: none` makes the provider rebuild the prompt without earlier
    // reasoning, which leaves everything after the first reasoning item
    // uncached. Ask with `auto` first; the provider enforces the ban only on
    // the retry after the model still emitted a call.
    prompt.tool_ban_local_only = terminal_completion_only && !provider_enforced;
}

/// One new generation per turn after a lost connection, from a confirmed tool
/// checkpoint or after a response that left no tool call behind. The task of the turn
/// owns it, because late input makes the turn loop start again within the same turn.
#[derive(Default)]
pub(crate) struct StreamInterruptionRecovery {
    used: bool,
    // Retain abandoned responses' accepted identities until a successor completes.
    // This is not a ledger keyed by arguments or by provider call ID alone.
    accepted_tool_items: HashMap<ResponseItemId, ResponseItem>,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run_sampling_request<'a>(
    sess: Arc<Session>,
    mut step_context: Arc<StepContext>,
    turn_diff_tracker: SharedTurnDiffTracker,
    client_session: &'a mut ModelClientSession,
    responses_metadata: &'a CodexResponsesMetadata,
    world_state: &'a mut Arc<WorldState>,
    prepare_input: impl std::future::Future<Output = CodexResult<PreparedPromptInput>> + 'a,
    prebuilt_router: &'a mut Option<Arc<ToolRouter>>,
    base_instructions: &'a BaseInstructions,
    preparation_timing_guard: &'a mut Option<TurnTimingGuard>,
    generation_request: GenerationRequestDisposition,
    soft_limit_waiver: bool,
    generation_id: ModelGenerationId,
    request_signals: SamplingRequestSignalCollector,
    pending_continuation_cause: &'a mut Option<ContinuationCause>,
    stream_interruption_recovery: &'a mut StreamInterruptionRecovery,
    cancellation_token: CancellationToken,
) -> impl std::future::Future<Output = CodexResult<(SamplingRequestResult, Arc<[ResponseItem]>)>> + 'a
{
    Box::pin(async move {
        let turn_context = Arc::clone(&step_context.turn);
        let terminal_completion_only = generation_request.terminal_completion_only;
        let router_preparation_guard = turn_context
            .turn_timing_state
            .begin_local_phase(TurnLocalPhase::RouterBuild);
        let cached_router = prebuilt_router.take();
        let mut router = choose_request_router(
            sess.as_ref(),
            &step_context,
            cached_router,
            terminal_completion_only,
            &cancellation_token,
        )
        .await?;
        step_context
            .set_tool_router(Arc::clone(&router))
            .map_err(|_| {
                CodexErr::Stream(
                    "sampling step tool router was already finalized".to_string(),
                    None,
                )
            })?;
        // Retain the finalized router for the next sampling boundary in this turn.
        // Its exposure identity is revalidated above, so genuine surface changes
        // still rebuild while ordinary tool continuations reuse the same registry.
        *prebuilt_router = Some(Arc::clone(&router));
        drop(router_preparation_guard);
        if step_context.needs_plugin_router() {
            *world_state = sess.record_step_world_state_if_changed(&step_context).await?;
        }
        record_tool_search_sources(&sess, &turn_context, &router).await?;
        let prepared_input = prepare_input.await?;
        let mut prepared_history = prepared_input.history_extent();
        let mut omitted_restored_user_images = prepared_input.omitted_restored_user_images();
        let scaffold_guard = turn_context
            .turn_timing_state
            .begin_local_phase(TurnLocalPhase::RequestTransformation);
        // Bind the scaffold and rollout manifest to the same finalized router
        // for both the initial input and an authoritative recovery snapshot.
        let resolve_surface = |prepared: &PreparedPromptInput, step: &StepContext, router: &Arc<ToolRouter>| {
            let scaffold = sess
                .request_scaffold_cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .resolve(prepared, &sess, router, step, base_instructions, terminal_completion_only);
            let previous_manifest_hash = sess
                .queued_tool_manifest_hash
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let manifest = router.tool_manifest_for_rollout(
                turn_context.as_ref(),
                previous_manifest_hash.as_deref(),
            );
            (scaffold, manifest)
        };
        let (mut request_scaffold, manifest) = resolve_surface(&prepared_input, &step_context, &router);
        let pending_tool_manifest = Arc::new(Mutex::new(Some(manifest)));

        drop(scaffold_guard);
        let worker_preparation_guard = turn_context
            .turn_timing_state
            .begin_local_phase(TurnLocalPhase::Preparation);
        let prepare_runtime = |step: &Arc<StepContext>| {
            let runtime = ToolCallRuntime::new(
                Arc::clone(&sess),
                Arc::clone(step),
                Arc::clone(&turn_diff_tracker),
            )
            .with_sampling_request_signals(request_signals.clone())
            .with_terminal_completion_only(terminal_completion_only);
            let worker = (!terminal_completion_only).then(|| {
                sess.services.code_mode_service.start_turn_worker(
                    &sess,
                    Arc::clone(step),
                    Arc::clone(&turn_diff_tracker),
                    request_signals.clone(),
                )
            });
            (runtime, worker)
        };
        let (mut tool_runtime, mut _code_mode_worker) = prepare_runtime(&step_context);
        drop(worker_preparation_guard);
        let max_retries = codex_model_provider_info::STREAM_MAX_RETRIES;
        let mut recovery_wait = ResponsesRecoveryWait::default();
        let mut retry_state = ResponsesStreamRetryState::new(max_retries, &mut recovery_wait);
        let recovery_episode_id = format!("{}:{}", generation_id.turn_id, generation_id.ordinal);
        let mut outer_attempt_ordinal = 0_u64;
        let mut outer_retry_reason = "initial";
        let mut accepted_attempt_input = prepared_input.shared_items();
        // Keep provider item identities across physical attempts. Ordered
        // delivery and call ID remapping still belong to each response.
        let accepted_tool_items = &mut stream_interruption_recovery.accepted_tool_items;
        // Set once a tool-free terminal request still produced a tool call.
        let mut provider_enforced_tool_ban = false;
        let prompt_construction_guard = turn_context
            .turn_timing_state
            .begin_local_phase(TurnLocalPhase::PromptConstruction);
        let mut prompt = build_projected_prompt_from_scaffold(
            &prepared_input,
            step_context.as_ref(),
            &request_scaffold,
        );
        enforce_terminal_prompt_contract(
            &mut prompt,
            terminal_completion_only,
            provider_enforced_tool_ban,
        );
        prompt.soft_limit_waiver = soft_limit_waiver;
        drop(prompt_construction_guard);
        turn_context
            .turn_timing_state
            .begin_model_generation_with_failure_metadata(
                pending_continuation_cause,
                &turn_context.session_source,
                generation_request.purpose,
                Some(generation_request.relevant_state_fingerprint.clone()),
                generation_request.failure_fingerprint.clone(),
            );
        if terminal_completion_only {
            // One row per terminal-only generation. A first attempt that still
            // called a tool adds a `terminal_tool_call_refused` row below, so
            // the two kinds give the refusal rate without the turn's timing.
            sess.record_diagnostic("terminal_generation", serde_json::json!({
                "turn_id": turn_context.sub_id,
            })).await;
        }
        loop {
            // During a logout or account switch a dispatched request carries no
            // credentials and is rejected; wait for the login instead.
            retry_state.check_retry_budget(&cancellation_token)?;
            if turn_context.provider.missing_required_credentials()
                && wait_for_account_change(
                    AccountChangeWait::MissingCredentials,
                    &mut retry_state,
                    sess.as_ref(),
                    turn_context.as_ref(),
                    &cancellation_token,
                )
                .await?
            {
                continue;
            }
            retry_state.begin_attempt(&turn_context, ResponsesStreamRequest::Sampling);
            let mut attempt_progress = SamplingAttemptProgress::default();
            let dispatch_before = turn_context.turn_timing_state.latest_model_dispatch_identity();
            let request_owner = turn_context.turn_timing_state.begin_model_request_owner();
            // The streaming/tool state machine is large in debug builds. Keep its
            // storage off the enclosing turn future without changing poll ownership.
            let attempt_result = Box::pin(try_run_sampling_request(
                tool_runtime.clone(),
                Arc::clone(&sess),
                Arc::clone(&turn_context),
                client_session,
                responses_metadata,
                Arc::clone(&turn_diff_tracker),
                &prompt,
                &generation_id,
                prepared_history,
                omitted_restored_user_images,
                preparation_timing_guard,
                Arc::clone(&pending_tool_manifest),
                step_context.user_intent_epoch,
                cancellation_token.child_token(),
                accepted_tool_items,
                !stream_interruption_recovery.used && !terminal_completion_only,
                &mut attempt_progress,
            ))
            .instrument(trace_span!(target: "codex_core::session::turn", "try_run_sampling_request",
                turn_id = %turn_context.sub_id,
                recovery_episode_id = %recovery_episode_id,
                outer_attempt_ordinal,
                outer_retry_reason,
                model = %turn_context.model_info.slug))
            .await;
            drop(request_owner);
            retry_state.set_failed_sampling_source(attempt_progress.retry_source.take());
            let dispatch_after = turn_context.turn_timing_state.latest_model_dispatch_identity();
            let proven_not_sent = matches!(&attempt_result,
                Err(CodexErr::ConnectionFailed(_) | CodexErr::PreDispatchRetryExhausted(_)) |
                Err(CodexErr::WebsocketRejected {
                    reason: codex_protocol::error::WebsocketRecoveryReason::ConnectionClosedBeforeDispatch,
                    ..
                }));
            if !proven_not_sent && dispatch_after.is_some() && dispatch_after != dispatch_before {
                prompt.soft_limit_waiver = false;
                // A cancelled or interrupted dispatch can have uploaded the
                // prompt even when no response event made it back. A refusal
                // known to have done no work leaves the prediction pending.
                if !attempt_progress.response_started
                    && !matches!(&attempt_result, Err(err) if err.is_overload_refusal())
                {
                    drop(super::ReliefLedger::of(&sess).claim_prediction());
                }
            }
            // Rejections can carry quota headers before a stream is returned.
            // Bind those updates to the account used by this physical dispatch too.
            sess.bind_rate_limit_account(&turn_context, client_session.dispatched_account().cloned())
                .await;
            let err = match attempt_result {
                Ok(output) => {
                    if let Some(lost) = attempt_progress.continued_after_interruption.take() {
                        stream_interruption_recovery.used = true;
                        // The checkpoint is saved, so the turn goes on even without a marker.
                        interruption::continue_turn(
                            &sess,
                            &turn_context,
                            &retry_state,
                            &response_stream_failure(lost, /*may_have_dispatched*/ true),
                            outer_attempt_ordinal,
                            &attempt_progress,
                            /*client_only_interruption*/ false,
                        )
                        .await;
                    } else if attempt_progress.response_completed {
                        // A steer or a pre-dispatch context refusal can return to the
                        // turn loop without consuming the interrupted checkpoint.
                        accepted_tool_items.clear();
                    }
                    return Ok((output, accepted_attempt_input));
                }
                Err(err) if turn_context.post_tool_stop_reason.get().is_some() => {
                    return Err(err);
                }
                Err(CodexErr::ContextWindowExceeded) => {
                    // A local refusal describes the proposed prompt, not
                    // consumed context. Only a provider overflow forces the
                    // live window full. The turn loop owns the refusal.
                    if turn_context.extension_data.get::<super::AdmissionRefusedProjection>().is_none() {
                        sess.set_total_tokens_full(&turn_context).await;
                    }
                    return Err(CodexErr::ContextWindowExceeded);
                }
                Err(CodexErr::Fatal(message))
                    if terminal_completion_only
                        && !provider_enforced_tool_ban
                        && message.contains(crate::tools::parallel::TERMINAL_ONLY_TOOL_CALL_REFUSAL) =>
                {
                    // The call was refused before it was recorded or run. Repeat
                    // the terminal request once with the provider enforcing the
                    // ban. The socket may still be draining the refused response.
                    provider_enforced_tool_ban = true;
                    client_session.replace_websocket_for_recovery();
                    // The refused call leaves no other record: this row is the
                    // only trace of the generation that is about to be repeated.
                    sess.record_diagnostic("terminal_tool_call_refused", serde_json::json!({
                        "turn_id": turn_context.sub_id,
                    })).await;
                    None
                }
                Err(CodexErr::UsageLimitReached(e)) => {
                    sess.record_refusal_quota(&turn_context, &e, client_session.quota_context()).await;
                    // A late quota frame is not a pre-acceptance rejection.
                    // Keep its snapshot, but do not resend after a reset or login.
                    if attempt_progress.response_started {
                        client_session.replace_websocket_for_recovery();
                        Some(response_stream_failure(
                            CodexErr::UsageLimitReached(e),
                            attempt_progress.response_started,
                        ))
                    } else {
                        // An account switch or limit reset makes the same request
                        // succeed; it does not spend the stream retry budget.
                        if !wait_for_account_change(
                            AccountChangeWait::UsageLimit(&e, client_session.dispatched_account()),
                            &mut retry_state,
                            sess.as_ref(),
                            turn_context.as_ref(),
                            &cancellation_token,
                        )
                        .await?
                        {
                            return Err(CodexErr::UsageLimitReached(e));
                        }
                        None
                    }
                }
                // After acceptance the work can be billed, so the turn must not take this
                // for a refusal and ask again without the image.
                Err(error @ CodexErr::InvalidImageRequest()) if attempt_progress.response_started => {
                    return Err(CodexErr::InvalidRequest(error.to_string()));
                }
                Err(err) => Some(err),
            };

            let mut follows_lost_response = false;
            if let Some(err) = err {
                let may_follow = !stream_interruption_recovery.used
                    && lost_response_can_be_followed(&attempt_progress, client_session, &err);
                let client_only_interruption = err.is_response_connection_interrupted()
                    && !attempt_progress.accepted_output
                    && !attempt_progress.provider_action_possible
                    && client_session.request_may_have_been_dispatched()
                    && client_session.client_executed_tools_only();
                let retry_result = if err.is_retryable() {
                    handle_retryable_response_stream_error(
                        &mut retry_state,
                        max_retries,
                        err,
                        client_session,
                        &sess,
                        &turn_context,
                        ResponsesStreamRequest::Sampling,
                        &cancellation_token,
                    )
                    .await
                } else {
                    Err(err)
                };
                if let Err(error) = retry_result {
                    follows_lost_response = may_follow
                        && !cancellation_token.is_cancelled()
                        && interruption::continue_turn(
                            &sess,
                            &turn_context,
                            &retry_state,
                            &error,
                            outer_attempt_ordinal,
                            &attempt_progress,
                            client_only_interruption,
                        )
                        .await;
                    if !follows_lost_response {
                        if let Some(unknown) = retry_state.unknown_outcome(&error) {
                            interruption::record(
                                &sess,
                                &turn_context,
                                unknown,
                                outer_attempt_ordinal,
                                &attempt_progress,
                                client_only_interruption,
                            )
                            .await;
                        }
                        return Err(error);
                    }
                    stream_interruption_recovery.used = true;
                    client_session.replace_websocket_for_recovery();
                    retry_state.begin_new_generation();
                }
            }
            turn_context.turn_timing_state.record_sampling_retry();
            outer_attempt_ordinal = outer_attempt_ordinal.saturating_add(1);
            outer_retry_reason = "response_stream_or_account_recovery";
            if follows_lost_response || attempt_progress.requires_authoritative_retry_input() {
                // Accepted output and the marker of a lost response invalidate the
                // request snapshot, not this recovery episode's retry budget.
                let authoring_epoch = step_context.user_intent_epoch;
                step_context = sess
                    .capture_step_context(Arc::clone(&turn_context))
                    .or_cancel(&cancellation_token)
                    .await??;
                Arc::make_mut(&mut step_context).user_intent_epoch = authoring_epoch;
                if !router_stays_valid(
                    sess.as_ref(),
                    step_context.as_ref(),
                    router.as_ref(),
                    terminal_completion_only,
                )
                .await
                {
                    router = built_tools(
                        sess.as_ref(),
                        &step_context,
                        &cancellation_token,
                    )
                    .await?;
                }
                step_context
                    .set_tool_router(Arc::clone(&router))
                    .map_err(|_| {
                        CodexErr::Fatal("recovery step router was already finalized".to_string())
                    })?;
                *prebuilt_router = Some(Arc::clone(&router));
                record_tool_search_sources(&sess, &turn_context, &router).await?;
                // This rebuilt attempt already captured fresh world state. Stage its delta
                // before taking history so the prompt and the retry's tools share it.
                *world_state = sess
                    .record_step_world_state_if_changed(step_context.as_ref())
                    .await?;
                let retry_input = prepare_sampling_prompt_for_client(
                    sess.clone_history().await,
                    turn_context.as_ref(),
                );
                let (scaffold, manifest) = resolve_surface(&retry_input, &step_context, &router);
                request_scaffold = scaffold;
                *pending_tool_manifest
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(manifest);
                accepted_attempt_input = retry_input.shared_items();
                prepared_history = retry_input.history_extent();
                omitted_restored_user_images = retry_input.omitted_restored_user_images();
                let soft_limit_waiver = prompt.soft_limit_waiver;
                prompt = build_projected_prompt_from_scaffold(
                    &retry_input,
                    step_context.as_ref(),
                    &request_scaffold,
                );
                prompt.soft_limit_waiver = soft_limit_waiver;
            } else {
                // No output was accepted. Replay the same logical request and
                // advertised capabilities, refreshing only the attempt's output budget.
                client_session.note_logical_request_replay();
                step_context = Arc::new(step_context.for_retry_attempt());
            }
            enforce_terminal_prompt_contract(
                &mut prompt,
                terminal_completion_only,
                provider_enforced_tool_ban,
            );
            (tool_runtime, _code_mode_worker) = prepare_runtime(&step_context);
        }
    })
}
