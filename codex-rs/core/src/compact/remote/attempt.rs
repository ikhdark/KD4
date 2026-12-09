use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use super::RemoteCompactionV2Output;
use super::history::REMOTE_COMPACTION_TRANSPORT_RESERVE_TOKENS;
use super::history::remote_compaction_input_limit;
use super::history::trim_function_call_history_to_fit_context_window_for_prompt;
use super::prepare_v2_retained_input_source;
use super::run_remote_compaction_request_v2;
use crate::Prompt;
use crate::client::ModelClientSession;
use crate::compact::analytics::CompactionAnalyticsDetails;
use crate::responses_metadata::CodexResponsesRequestKind;
use crate::responses_metadata::CompactionTurnMetadata;
use crate::responses_retry::ResponsesRecoveryWait;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn::build_projected_prompt;
use crate::session::turn::built_tools;
use crate::session::turn::prepare_sampling_prompt_with_workspace_identity;
use crate::session::turn::prompt_token_estimates;
use crate::session::turn::validation_mode_base_instructions;
use codex_analytics::SkillInvocation;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::TokenUsage;
use tokio_util::sync::CancellationToken;
use tracing::info;

static COMPACTION_BUDGET_OBSERVATION_ID: AtomicU64 = AtomicU64::new(0);

fn budget_observation(value: serde_json::Value) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr().lock(), "kdr_compaction_budget {value}");
}

pub(super) struct RemoteCompactV2Attempt {
    pub(super) retained_input: crate::compact::history::TaskInputCheckpoint,
    pub(super) compaction_output: ResponseItem,
    pub(super) token_usage: Option<TokenUsage>,
    /// Keeps a session created for standalone compaction alive through lifecycle completion.
    pub(super) owned_client_session: Option<ModelClientSession>,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_remote_compact_v2_attempt(
    sess: &Arc<Session>,
    step_context: &Arc<StepContext>,
    selected_skill_invocations: &[SkillInvocation],
    client_session: Option<&mut ModelClientSession>,
    compaction_metadata: CompactionTurnMetadata,
    analytics_details: &mut CompactionAnalyticsDetails,
    recovery_wait: &mut ResponsesRecoveryWait,
    cancellation_token: &CancellationToken,
) -> CodexResult<RemoteCompactV2Attempt> {
    let turn_context = &step_context.turn;
    let source_history = sess.clone_history().await;
    let mut history = source_history.clone();
    // The turn's own rendered instructions, so the compaction request shares its cached prefix.
    let base_instructions = validation_mode_base_instructions(turn_context).await.as_ref().clone();
    // Keep skill-promoted MCP entries at the same exposure as sampling, while
    // still resolving the catalog and deferred activations for this step.
    let tool_router = built_tools(
        sess.as_ref(),
        step_context,
        selected_skill_invocations,
        cancellation_token,
    )
    .await?;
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
        prompt.output_schema_strict = true;
        let effort_update = Session::compaction_reasoning_effort_update(
            turn_context,
            &prompt.input,
            selected_effort.as_ref(),
            request_effort.as_ref(),
        );
        append_compaction_trigger(&mut prompt, effort_update);
        prompt
    };
    let (mut prompt, estimated_deleted_tokens) = {
        let project = |history| {
            let prepared = prepare_sampling_prompt_with_workspace_identity(
                history,
                turn_context,
                None,
                sess.services.git_workspace.as_ref(),
            );
            build_prompt(&prepared)
        };
        let mut prompt = project(history.clone());
        let measured_input = largest_compaction_request_input(&prompt);
        let tool_tokens =
            i64::try_from(prompt.tools.serialized().len().div_ceil(4)).unwrap_or(i64::MAX);
        let observation_id = (std::env::var_os("CODEX_KDR_COMPACTION_BUDGET_OBSERVE")
            .as_deref() == Some(std::ffi::OsStr::new("1")))
        .then(|| COMPACTION_BUDGET_OBSERVATION_ID.fetch_add(1, Ordering::Relaxed));
        let mut occurrence_ids = std::collections::HashMap::new();
        let mut next_occurrence_id = 0_usize;
        let mut occurrences = |items: &[ResponseItem]| {
            items
                .iter()
                .enumerate()
                .filter_map(|(index, item)| {
                    let (kind, is_call, id) = crate::tool_occurrence::history_identity(item)?;
                    let ordinal = *occurrence_ids.entry((kind, id.to_owned())).or_insert_with(|| {
                        let ordinal = next_occurrence_id;
                        next_occurrence_id += 1;
                        ordinal
                    });
                    Some(serde_json::json!([index, kind, is_call, ordinal]))
                })
                .collect::<Vec<_>>()
        };
        let estimates = prompt_token_estimates(sess, turn_context, &prompt).await;
        let model_window = turn_context.model_context_window();
        let effective_window = model_window.map(remote_compaction_input_limit);
        let trim_considered =
            effective_window.is_some_and(|limit| estimates.calibrated_tokens >= limit);
        if let Some(id) = observation_id {
            budget_observation(serde_json::json!({
                "phase": "pretrim", "id": id,
                "model_window": model_window,
                "calibrated_tokens": estimates.calibrated_tokens,
                "admission_local_tokens": estimates.local_tokens,
                "occurrences": occurrences(history.raw_items()),
            }));
        }
        let (rewritten_outputs, estimated_deleted_tokens) = if !trim_considered {
            (0, 0)
        } else {
            trim_function_call_history_to_fit_context_window_for_prompt(
                &mut history,
                turn_context.as_ref(),
                &base_instructions,
                Some(&measured_input),
                tool_tokens,
                observation_id,
            )
        };
        if let Some(id) = observation_id {
            budget_observation(serde_json::json!({
                "phase": "posttrim", "id": id, "rewritten_outputs": rewritten_outputs,
                "estimated_deleted_tokens": estimated_deleted_tokens,
                "occurrences": occurrences(history.raw_items()),
            }));
        }
        let final_estimates = if rewritten_outputs > 0 {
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
                estimated_deleted_tokens,
                decision = if refused { "refused" } else if effective_window.is_some() { "fit" } else { "unchecked" },
            },
            "remote compaction request fit evaluated"
        );
        if refused {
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
    prompt.stream_progress_timeout = Some(super::remote_compaction_progress_timeout(
        turn_context.provider.info(),
    ));
    prompt.http_response_header_timeout = Some(super::remote_compaction_http_header_timeout(
        turn_context.provider.info(),
    ));
    let compaction_output_result = run_remote_compaction_request_v2(
        sess,
        turn_context.as_ref(),
        request_effort,
        client_session,
        &prompt,
        &responses_metadata,
        recovery_wait,
        cancellation_token,
    )
    .await;
    let RemoteCompactionV2Output {
        compaction_output,
        token_usage,
    } = compaction_output_result?;
    Ok(RemoteCompactV2Attempt {
        retained_input,
        compaction_output,
        token_usage,
        owned_client_session,
    })
}

fn largest_compaction_request_input(prompt: &Prompt) -> Arc<[ResponseItem]> {
    // Transport fallback still needs the largest complete representation, but
    // shared representations need only one estimate.
    let mut measured: Vec<(&Arc<[ResponseItem]>, i64)> = Vec::with_capacity(4);
    for input in [
        &prompt.input,
        &prompt.stable_context_fallback_input,
        &prompt.tool_history_fallback_input,
        &prompt.stable_context_tool_history_fallback_input,
    ] {
        let tokens = measured
            .iter()
            .find(|(previous, _)| Arc::ptr_eq(previous, input))
            .map(|(_, tokens)| *tokens)
            .unwrap_or_else(|| {
                input
                    .iter()
                    .map(crate::context_manager::estimate_item_token_count)
                    .fold(0_i64, i64::saturating_add)
            });
        measured.push((input, tokens));
    }
    measured
        .into_iter()
        .max_by_key(|(_, tokens)| *tokens)
        .map(|(input, _)| Arc::clone(input))
        .unwrap_or_else(|| Arc::clone(&prompt.input))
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
    // The suffix changes History even though the projected prefix is unchanged.
    prompt.digests.history = None;
    // Preserve sharing established by prompt projection. Pointer identity is
    // sufficient; do not compare large distinct transcripts for equality.
    type SharedInput = Arc<[ResponseItem]>;
    let mut appended: Vec<(SharedInput, SharedInput)> = Vec::with_capacity(4);
    for input in [
        &mut prompt.input,
        &mut prompt.stable_context_fallback_input,
        &mut prompt.tool_history_fallback_input,
        &mut prompt.stable_context_tool_history_fallback_input,
    ] {
        if let Some((_, replacement)) = appended
            .iter()
            .find(|(original, _)| Arc::ptr_eq(original, input))
        {
            *input = Arc::clone(replacement);
        } else {
            let mut items = input.to_vec();
            items.extend(suffix.iter().cloned());
            let replacement: Arc<[ResponseItem]> = items.into();
            appended.push((Arc::clone(input), Arc::clone(&replacement)));
            *input = replacement;
        }
    }
}
