//! One compaction attempt from source history to checkpoint.

use std::sync::Arc;

use super::RemoteCompactionV2Output;
use crate::compact::remote::fit::REMOTE_COMPACTION_TRANSPORT_RESERVE_TOKENS;
use crate::compact::remote::fit::remote_compaction_input_limit;
use crate::compact::remote::fit::trim_function_call_history_to_fit_context_window_for_prompt;
use super::request_checkpoint_beside_turn;
use super::run_remote_compaction_request_v2;
use crate::Prompt;
use crate::client::ModelClientSession;
use crate::compact::analytics::CompactionAnalyticsDetails;
use crate::context_manager::ContextManager;
use crate::responses_metadata::CodexResponsesRequestKind;
use crate::responses_metadata::CompactionTurnMetadata;
use crate::responses_retry::AccountChangeIdentity;
use crate::responses_retry::ResponsesRecoveryWait;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn::CONTEXT_PRESSURE_KEPT_GENERATIONS;
use crate::session::turn::ImageUse;
use crate::session::turn::build_projected_prompt;
use crate::session::turn::built_tools;
use crate::session::turn::leave_out_images;
use crate::session::turn::prompt_token_estimates;
use crate::session::turn::policy_base_instructions;
use crate::tools::ToolRouter;
use crate::turn_timing::TurnTimingState;
use codex_analytics::CompactionReason;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::TokenUsage;
use tokio_util::sync::CancellationToken;
use tracing::info;

/// How the provider request relates to the turn.
pub(in crate::compact) enum RequestLane<'a> {
    /// The turn waits for it, with the retries and notices of its own requests.
    Turn(&'a mut ResponsesRecoveryWait),
    /// The turn goes on meanwhile. One silent attempt with the tools of the last
    /// request, so that its cached prefix is reused.
    Beside {
        tool_router: &'a Arc<ToolRouter>,
        timing: &'a Arc<TurnTimingState>,
    },
}

pub(in crate::compact) struct RemoteCompactV2Attempt {
    /// The history that the checkpoint replaces.
    pub(in crate::compact) source_history: ContextManager,
    /// Only this account can read the checkpoint.
    pub(in crate::compact) account: Option<AccountChangeIdentity>,
    pub(super) retained_input: crate::compact::history::TaskInputCheckpoint,
    pub(super) compaction_output: ResponseItem,
    pub(super) token_usage: Option<TokenUsage>,
    /// Keeps a session created for standalone compaction alive through lifecycle completion.
    pub(super) owned_client_session: Option<ModelClientSession>,
}

#[allow(clippy::too_many_arguments)]
pub(in crate::compact) async fn run_remote_compact_v2_attempt(
    sess: &Arc<Session>,
    step_context: &Arc<StepContext>,
    client_session: Option<&mut ModelClientSession>,
    compaction_metadata: CompactionTurnMetadata,
    analytics_details: &mut CompactionAnalyticsDetails,
    source_history: ContextManager,
    lane: RequestLane<'_>,
    cancellation_token: &CancellationToken,
) -> CodexResult<RemoteCompactV2Attempt> {
    let turn_context = &step_context.turn;
    let mut history = source_history.clone();
    // The turn's own rendered instructions, so the compaction request shares its cached prefix.
    let base_instructions = policy_base_instructions(turn_context).as_ref().clone();
    let tool_router = match &lane {
        RequestLane::Turn(_) => {
            built_tools(
                sess.as_ref(),
                step_context,
                cancellation_token,
            )
            .await?
        }
        RequestLane::Beside { tool_router, .. } => Arc::clone(tool_router),
    };
    let mut owned_client_session = None;
    let client_session = match client_session {
        Some(client_session) => client_session,
        None => owned_client_session.insert(sess.services.model_client.new_session()),
    };
    let (selected_effort, request_effort) = sess.compaction_reasoning_efforts(turn_context).await;
    crate::client::validate_request_effort_for_model(
        &turn_context.model_info,
        selected_effort.as_ref(),
    ).map_err(codex_protocol::error::CodexErr::InvalidRequest)?;
    let build_prompt = |prepared: &crate::context_manager::PreparedPromptInput| {
        let mut prompt = build_projected_prompt(
            sess.as_ref(),
            prepared,
            &tool_router,
            step_context.as_ref(),
            base_instructions.clone(),
        );
        prompt.output_schema = None;
        let effort_update = Session::compaction_reasoning_effort_update(
            turn_context,
            &prompt.input,
            selected_effort.as_ref(),
            request_effort.as_ref(),
        );
        append_compaction_trigger(&mut prompt, effort_update);
        match leave_out_images(sess, turn_context, &prompt, ImageUse::Summary) {
            Some(usable) => usable.prompt,
            None => prompt,
        }
    };
    let (mut prompt, estimated_deleted_tokens) = {
        // A private compaction attempt, including a refusal or cancellation,
        // must not advance the live sampling continuation anchor.
        let project = |history: crate::context_manager::ContextManager| {
            let prepared = history.preview_sampling_prompt(&turn_context.model_info.input_modalities);
            build_prompt(&prepared)
        };
        let mut prompt = project(history.clone());
        let tool_tokens =
            i64::try_from(prompt.tools.serialized().len().div_ceil(4)).unwrap_or(i64::MAX);
        let estimates = prompt_token_estimates(sess, turn_context, &prompt).await;
        let model_window = turn_context.model_context_window();
        let effective_window = model_window.map(remote_compaction_input_limit);
        let trim_considered =
            effective_window.is_some_and(|limit| estimates.calibrated_tokens >= limit);
        let (rewritten_outputs, estimated_deleted_tokens) = if !trim_considered {
            (0, 0)
        } else {
            trim_function_call_history_to_fit_context_window_for_prompt(
                &mut history,
                turn_context.as_ref(),
                &base_instructions,
                &prompt.input,
                tool_tokens,
                estimates.calibrated_tokens,
            )
        };
        let mut final_estimates = if rewritten_outputs > 0 {
            info!(
                target: "codex_core::compact_remote_v2::attempt",
                turn_id = %turn_context.sub_id,
                rewritten_outputs,
                "rewrote history outputs before remote compaction v2"
            );
            prompt = project(history.clone());
            prompt_token_estimates(sess, turn_context, &prompt).await
        } else {
            estimates
        };
        // Search receipts alone cannot shrink ordinary function or Code Mode
        // results. Try exact consumed-output pins on a private projection only;
        // retention and installation still use the original source identities.
        let mut selected_for_pinning = 0;
        let mut deferred_unread = false;
        let mut superseded_notices = 0;
        let mut retired_reasoning = false;
        if let Some(limit) = effective_window
            .filter(|limit| final_estimates.calibrated_tokens >= *limit)
        {
            let deficit = final_estimates.local_tokens.max(final_estimates.calibrated_tokens)
                .abs_diff(limit).saturating_add(1);
            // Pair estimates can differ from the formatted fallback views.
            // If the targeted batch misses, allow one all-eligible projection.
            let mut candidate = history.clone();
            for target in [deficit, u64::MAX] {
                if cancellation_token.is_cancelled() {
                    return Err(codex_protocol::error::CodexErr::TurnAborted);
                }
                let (ids, saved) = history.tool_history_state_ref().compaction_retirement_selection(
                    history.raw_items(), CONTEXT_PRESSURE_KEPT_GENERATIONS, target,
                );
                if ids.is_empty() || ids.len() == selected_for_pinning {
                    break;
                }
                let checkpoint = crate::tool_history::pressure_retirement_checkpoint(
                    &ids,
                    crate::tool_history::PressureRetirementTrigger::ContextLimit,
                    serde_json::Value::Null,
                    /*index*/ None,
                );
                candidate = history.clone();
                candidate.record_items(
                    std::iter::once(&checkpoint),
                    turn_context.model_info.truncation_policy.into(),
                );
                let trial = project(candidate.clone());
                let trial_estimates = prompt_token_estimates(sess, turn_context, &trial).await;
                selected_for_pinning = ids.len();
                prompt = trial;
                final_estimates = trial_estimates;
                if final_estimates.calibrated_tokens < limit || saved < target {
                    break;
                }
            }
            // Keep any pins already selected. Never feed this private view
            // into retention, provenance or the durable history comparison.
            if final_estimates.calibrated_tokens >= limit
                && let Some(items) =
                    crate::compact::history::defer_unread_compaction_items(candidate.raw_items())
            {
                if cancellation_token.is_cancelled() {
                    return Err(codex_protocol::error::CodexErr::TurnAborted);
                }
                candidate.replace(items);
                prompt = project(candidate.clone());
                final_estimates = prompt_token_estimates(sess, turn_context, &prompt).await;
                deferred_unread = true;
            }
            // Only the private summarizer can reset a sent prefix here. Moving
            // an identical notice may lose calibration without saving anything:
            // require real formatted shrinkage as well as a fresh fit check.
            for with_reasoning in [false, true] {
                if final_estimates.calibrated_tokens < limit {
                    break;
                }
                if cancellation_token.is_cancelled() {
                    return Err(codex_protocol::error::CodexErr::TurnAborted);
                }
                if with_reasoning {
                    // This is pressure on the private request, not a durable
                    // retirement on model switch. Even a new compaction hash
                    // needs a fresh destination checkpoint; only local span
                    // proofs transfer, never a prior model's fit or summary.
                    match compaction_metadata.reason() {
                        CompactionReason::UserRequested => break,
                        CompactionReason::ContextLimit
                        | CompactionReason::ModelDownshift
                        | CompactionReason::CompHashChanged => {}
                    }
                    // A private replace (search receipts or unread deferral)
                    // clears the generation ledger. Bind proofs at the source;
                    // sampling validates positions and hashes on the candidate.
                    let evidence = source_history.reasoning_retirement_evidence(serde_json::Value::Null);
                    if evidence.is_null() {
                        break;
                    }
                    let checkpoint = crate::tool_history::pressure_retirement_checkpoint(
                        &[],
                        crate::tool_history::PressureRetirementTrigger::ContextLimit,
                        evidence,
                        /*index*/ None,
                    );
                    candidate.record_items(
                        std::iter::once(&checkpoint),
                        turn_context.model_info.truncation_policy.into(),
                    );
                }
                let (trial, count) = match candidate.clone().preview_compaction_without_superseded_notices(
                    &turn_context.model_info.input_modalities,
                ) {
                    Some((prepared, count)) => (build_prompt(&prepared), count),
                    None if with_reasoning => (project(candidate.clone()), 0),
                    None => continue,
                };
                let trial_estimates = prompt_token_estimates(sess, turn_context, &trial).await;
                if trial_estimates.local_tokens < final_estimates.local_tokens
                    && trial_estimates.calibrated_tokens < final_estimates.calibrated_tokens
                {
                    prompt = trial;
                    final_estimates = trial_estimates;
                    superseded_notices = count;
                    retired_reasoning = with_reasoning;
                }
            }
        }
        // Trimming is best effort, not a fit receipt. The final projected
        // request must fit below the same reserved limit as the pretrim check.
        let refused =
            effective_window.is_some_and(|limit| final_estimates.calibrated_tokens >= limit);
        info!(
            target: "codex_core::compact",
            {
                event.name = "codex.compaction.fit_decision",
                implementation = "remote_v2",
                thread_id = %sess.thread_id,
                turn_id = %turn_context.sub_id,
                context_window = ?model_window,
                effective_window = ?effective_window,
                reserve_tokens = REMOTE_COMPACTION_TRANSPORT_RESERVE_TOKENS,
                initial_local_tokens = estimates.local_tokens,
                initial_calibrated_tokens = estimates.calibrated_tokens,
                final_local_tokens = final_estimates.local_tokens,
                final_calibrated_tokens = final_estimates.calibrated_tokens,
                trim_considered,
                rewritten_outputs,
                selected_for_pinning,
                deferred_unread,
                superseded_notices,
                retired_reasoning,
                estimated_deleted_tokens,
                decision = if refused { "refused" } else if effective_window.is_some() { "fit" } else { "unchecked" },
            },
            "remote compaction request fit evaluated"
        );
        if refused {
            sess.record_diagnostic("remote_compaction_fit_refused", serde_json::json!({
                "turn_id": turn_context.sub_id,
                "effective_window": effective_window,
                "initial_calibrated_tokens": estimates.calibrated_tokens,
                "final_calibrated_tokens": final_estimates.calibrated_tokens,
                "final_local_tokens": final_estimates.local_tokens,
                "rewritten_outputs": rewritten_outputs,
                "selected_for_pinning": selected_for_pinning,
                "deferred_unread": deferred_unread,
                "superseded_notices": superseded_notices,
                "retired_reasoning": retired_reasoning,
            })).await;
            return Err(codex_protocol::error::CodexErr::ContextWindowExceeded);
        }
        (prompt, estimated_deleted_tokens)
    };
    if estimated_deleted_tokens > 0 {
        let max_local_deleted_tokens = sess
            .estimated_tokens_after_last_model_generated_item()
            .await;
        analytics_details.active_context_tokens_before = analytics_details
            .active_context_tokens_before
            .map(|active_context_tokens_before| {
                active_context_tokens_before
                    .saturating_sub(estimated_deleted_tokens.min(max_local_deleted_tokens))
            });
    }

    // Required recovery must be available before spending a provider request.
    // Use source IDs, not the lossy sampling projection or synthetic trigger.
    // Retention is awaited to completion: cancellation must not detach writes.
    let retained_input =
        prepare_v2_retained_input_source(sess, history.raw_items(), source_history.raw_items())
            .await?;
    {
        let current_history = sess.clone_history().await;
        let mut reference_items = current_history.raw_items().to_vec();
        reference_items.extend(retained_input.items.iter().cloned());
        if let Some(plan) = crate::compact::recovery::retained_plan_context(sess).await? {
            reference_items.push(plan);
        }
        // Installation rechecks the live plan and pins after the provider wait.
        // Existing content-addressed retention reuses unchanged recovery bytes.
        sess.compaction_artifact_pins(&current_history.tool_history_state(), &reference_items)
            .await?;
    }
    if cancellation_token.is_cancelled() {
        return Err(codex_protocol::error::CodexErr::TurnAborted);
    }

    let window_id = sess.current_window_id().await;
    let responses_metadata = turn_context.turn_metadata_state.to_responses_metadata(
        sess.installation_id.clone(),
        window_id,
        CodexResponsesRequestKind::Compaction(compaction_metadata),
    );
    prompt.stream_progress_timeout = Some(super::remote_compaction_progress_timeout());
    let compaction_output_result = match lane {
        RequestLane::Turn(recovery_wait) => {
            run_remote_compaction_request_v2(
                sess,
                turn_context.as_ref(),
                request_effort,
                client_session,
                &prompt,
                &responses_metadata,
                recovery_wait,
                cancellation_token,
            )
            .await
        }
        RequestLane::Beside { timing, .. } => {
            request_checkpoint_beside_turn(
                sess,
                turn_context.as_ref(),
                request_effort,
                client_session,
                &prompt,
                &responses_metadata,
                timing,
                cancellation_token,
            )
            .await
        }
    };
    let RemoteCompactionV2Output {
        compaction_output,
        token_usage,
    } = compaction_output_result?;
    let account = client_session.dispatched_account().cloned();
    Ok(RemoteCompactV2Attempt {
        source_history,
        account,
        retained_input,
        compaction_output,
        token_usage,
        owned_client_session,
    })
}

/// Appends the trigger, preceded by the selected effort's update when sampling
/// has not recorded it yet, so the compaction runs at the turn's effort.
fn append_compaction_trigger(prompt: &mut Prompt, effort_update: Option<ResponseItem>) {
    let suffix: Vec<ResponseItem> = effort_update
        .into_iter()
        .chain([ResponseItem::CompactionTrigger {}])
        .collect();
    prompt.prompt_provenance = prompt
        .prompt_provenance
        .with_appended_items(&suffix, &prompt.stable_context_manifest);
    prompt.input = prompt.input.iter().cloned().chain(suffix).collect();
}

pub(super) async fn prepare_v2_retained_input_source(
    sess: &Session,
    prompt_input: &[ResponseItem],
    untrimmed_items: &[ResponseItem],
) -> CodexResult<super::super::history::TaskInputCheckpoint> {
    super::super::recovery::prepare_remote_task_input_checkpoint(sess, prompt_input, untrimmed_items).await
}
