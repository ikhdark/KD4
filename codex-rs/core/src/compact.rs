//! Compaction entry points and local model orchestration.
//!
//! The local checkpoint format lives in `summary`. Replacement history and
//! exact recovery are handled by `history` and `recovery`; opaque provider
//! checkpoints use the `remote` path.

mod analytics;
mod history;
pub(crate) mod model_fallback;
pub(crate) mod provenance;
mod recovery;
pub(crate) mod remote;
mod summary;

use analytics::CompactionAnalyticsAttempt;
use analytics::CompactionAnalyticsDetails;
use analytics::compaction_status_from_result;
use recovery::bound_compaction_tool_outputs;
use recovery::install_text_recovery_sidecar;
use recovery::local_compaction_source_recovery;
use recovery::persist_compaction_recovery;
use recovery::retained_plan_context;
use summary::compaction_rebase_prompt;
use summary::compaction_rebase_sections;
use summary::compaction_update_budget_prompt;
use summary::generated_summary_recovery_canonical;
use summary::has_compaction_section;
use summary::local_compaction_output_schema;
use summary::rebased_compaction_summary;
use summary::render_structured_compaction_summary;
use summary::validated_compaction_summary;

use history::build_bounded_input_history;
use history::can_reuse_previous_summary;
use history::inherited_image_omission_count;
use history::parse_image_omission_count;
use history::compaction_image_omission_marker;
use history::compaction_output_call_id;
use history::compaction_summary_item_with_artifact_pins;
use history::compaction_summary_items;
use history::is_compaction_model_generated_item;
use history::latest_summary_message;
use history::new_omission_receipt_ids;

pub use history::content_items_to_text;
pub(crate) use history::build_compacted_history;
pub(crate) use history::collect_user_messages;
pub(crate) use history::compaction_context_message;
pub(crate) use history::has_authoritative_task_state_context;
pub(crate) use history::insert_compaction_initial_context;
pub(crate) use history::is_compaction_summary_item;
pub(crate) use history::strip_compaction_startup_envelopes;
pub(crate) use history::task_compaction_items;

use std::sync::Arc;

use crate::Prompt;
use crate::client::ModelClientSession;
use crate::client_common::ResponseAttemptIdentity;
use crate::client_common::ResponseEvent;
use crate::context::world_state::WorldState;
use crate::context::world_state::WorldStateSnapshot;
use crate::hook_runtime::run_post_compact_hook_gate;
use crate::hook_runtime::run_pre_compact_hook_gate;
use crate::responses_metadata::CodexResponsesMetadata;
use crate::responses_metadata::CodexResponsesRequestKind;
use crate::responses_metadata::CompactionTurnMetadata;
use crate::responses_retry::ResponsesRecoveryWait;
use crate::responses_retry::ResponsesStreamRequest;
use crate::responses_retry::ResponsesStreamRetryState;
use crate::responses_retry::handle_retryable_response_stream_error;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use codex_analytics::CompactionImplementation;
use codex_analytics::CompactionPhase;
use codex_analytics::CompactionReason;
use codex_analytics::CompactionStatus;
use codex_analytics::CompactionTrigger;
use codex_analytics::SkillInvocation;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::items::ContextCompactionItem;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseInputItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ReasoningEffort;
use codex_protocol::protocol::CompactedItem;
use codex_protocol::protocol::CompactionMode;
use codex_protocol::protocol::CompactionOperation;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::TokenUsage;
use codex_protocol::protocol::TurnStartedEvent;
use codex_protocol::protocol::WarningEvent;
use codex_protocol::user_input::UserInput;
use codex_utils_output_truncation::approx_token_count;
use futures::prelude::*;
use tokio_util::sync::CancellationToken;

use codex_model_provider_info::ModelProviderInfo;

use codex_prompts::COMPACT_TASK_STATE_MAX_TOKENS;
use codex_prompts::COMPACTION_SECTIONS;
pub use codex_prompts::COMPACTION_BASE_INSTRUCTIONS;
pub use codex_prompts::INCREMENTAL_SUMMARIZATION_PROMPT;
pub use codex_prompts::SUMMARIZATION_PROMPT;
pub use codex_prompts::SUMMARY_PREFIX;
///
/// Pre-turn/manual compaction variants use `AtStart` so the next request retains the same
/// cacheable initial-context prefix instead of appending a fresh copy after the summary.
#[derive(Clone, Debug)]
pub(crate) enum InitialContextInjection {
    AtStart(Arc<WorldState>),
}

pub(crate) async fn build_compaction_initial_context(
    sess: &Session,
    turn_context: &TurnContext,
    initial_context_injection: &InitialContextInjection,
) -> (
    Vec<ResponseItem>,
    Option<WorldStateSnapshot>,
    Vec<codex_protocol::protocol::ContextFragmentDigest>,
) {
    // Return the rendered state with its items so history and its baseline stay identical.
    match initial_context_injection {
        InitialContextInjection::AtStart(world_state) => {
            let (mut items, delivered_snapshot, fragment_digests) = sess
                .build_initial_context_with_world_state_and_provenance(
                    turn_context,
                    world_state.as_ref(),
                )
                .await;
            if let Some(inventory) = sess
                .services
                .unified_exec_manager
                .compaction_process_inventory()
                .await
            {
                items.push(inventory);
            }
            (items, Some(delivered_snapshot), fragment_digests)
        }
    }
}

pub(crate) fn should_use_remote_compact_task(
    provider: &ModelProviderInfo,
    compact_prompt: Option<&str>,
) -> bool {
    provider.supports_remote_compaction() && compact_prompt.is_none()
}

fn incremental_summarization_prompt(compact_prompt: Option<&str>) -> Option<&'static str> {
    // Both entrypoints already supply the custom prompt as the initial input.
    // Only the default prompt needs additional incremental-summary guidance.
    compact_prompt
        .is_none()
        .then_some(INCREMENTAL_SUMMARIZATION_PROMPT)
}

fn select_compaction_input(
    input: &mut [UserInput],
    previous: Option<&str>,
    compact_prompt: Option<&str>,
    rebase_sections: &[usize],
) {
    if let Some(prompt) = incremental_summarization_prompt(compact_prompt)
        && let [UserInput::Text { text, .. }] = input
        && text == SUMMARIZATION_PROMPT
    {
        // Select one default contract without changing caller-authored input.
        *text = match previous {
            Some(previous) => format!(
                "{prompt}{}{}",
                compaction_rebase_prompt(rebase_sections),
                compaction_update_budget_prompt(previous, rebase_sections)
            ),
            // The prefix is installed by the harness, not generated by the model.
            None => {
                let remaining = COMPACT_TASK_STATE_MAX_TOKENS
                    .saturating_sub(approx_token_count(SUMMARY_PREFIX) + 1);
                format!(
                    "{SUMMARIZATION_PROMPT}\nFirst-request output budget: at most {remaining} tokens for this response, including headings. The harness adds the checkpoint prefix separately; the {COMPACT_TASK_STATE_MAX_TOKENS}-token target includes that prefix. Preserve obligations and qualifications."
                )
            }
        };
    }
}

pub(crate) struct InlineAutoCompactReuse<'a> {
    pub(crate) client_session: &'a mut ModelClientSession,
    pub(crate) selected_skill_invocations: &'a [SkillInvocation],
    pub(crate) prefetched_workspace_identity:
        Option<&'a Option<crate::git_workspace::WorkspaceEvidenceIdentity>>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "Preserve explicit compaction context, publication options, and cancellation"
)]
pub(crate) async fn run_inline_auto_compact_task(
    sess: Arc<Session>,
    turn_context: Arc<TurnContext>,
    reuse: InlineAutoCompactReuse<'_>,
    initial_context_injection: InitialContextInjection,
    reason: CompactionReason,
    phase: CompactionPhase,
    emit_error_event: bool,
    run_pre_compact_hook: bool,
    recovery_wait: &mut ResponsesRecoveryWait,
    cancellation_token: &CancellationToken,
) -> CodexResult<()> {
    let InlineAutoCompactReuse {
        client_session,
        selected_skill_invocations,
        prefetched_workspace_identity,
    } = reuse;
    let prompt = turn_context
        .config
        .compact_prompt
        .as_deref()
        .unwrap_or(SUMMARIZATION_PROMPT)
        .to_string();
    let input = vec![UserInput::Text {
        text: prompt,
        // Compaction prompt is synthesized; no UI element ranges to preserve.
        text_elements: Vec::new(),
    }];

    run_compact_task_inner(
        sess,
        turn_context,
        Some(client_session),
        selected_skill_invocations,
        prefetched_workspace_identity,
        input,
        initial_context_injection,
        CompactionTrigger::Auto,
        reason,
        phase,
        emit_error_event,
        run_pre_compact_hook,
        recovery_wait,
        cancellation_token,
    )
    .await?;
    Ok(())
}

pub(crate) async fn run_compact_task(
    sess: Arc<Session>,
    turn_context: Arc<TurnContext>,
    input: Vec<UserInput>,
    cancellation_token: &CancellationToken,
) -> CodexResult<()> {
    let start_event = EventMsg::TurnStarted(TurnStartedEvent {
        turn_id: turn_context.sub_id.clone(),
        trace_id: turn_context.trace_id.clone(),
        started_at: turn_context.turn_timing_state.started_at_unix_secs().await,
        model_context_window: turn_context.model_context_window(),
        collaboration_mode_kind: turn_context.collaboration_mode.mode,
    });
    sess.send_event(&turn_context, start_event).await;
    let step_context = sess.capture_step_context(Arc::clone(&turn_context)).await?;
    let world_state = Arc::new(sess.build_world_state_for_step(step_context.as_ref()).await);
    let mut recovery_wait = ResponsesRecoveryWait::default();
    run_compact_task_with_initial_context(
        sess,
        turn_context,
        input,
        InitialContextInjection::AtStart(world_state),
        /*run_pre_compact_hook*/ true,
        &mut recovery_wait,
        cancellation_token,
    )
    .await
}

/// Continue a standalone compaction turn, including a failed remote attempt,
/// without emitting another TurnStarted or recapturing its initial context.
/// A caller whose earlier attempt in this turn already passed the PreCompact
/// gate passes `run_pre_compact_hook: false` so the hook runs once per turn.
pub(crate) async fn run_compact_task_with_initial_context(
    sess: Arc<Session>,
    turn_context: Arc<TurnContext>,
    input: Vec<UserInput>,
    initial_context_injection: InitialContextInjection,
    run_pre_compact_hook: bool,
    recovery_wait: &mut ResponsesRecoveryWait,
    cancellation_token: &CancellationToken,
) -> CodexResult<()> {
    run_compact_task_inner(
        sess,
        turn_context,
        // A standalone compaction turn has no in-flight sampling session to inherit.
        /*client_session*/
        None,
        /*selected_skill_invocations*/ &[],
        /*prefetched_workspace_identity*/ None,
        input,
        initial_context_injection,
        CompactionTrigger::Manual,
        CompactionReason::UserRequested,
        CompactionPhase::StandaloneTurn,
        /*emit_error_event*/ true,
        run_pre_compact_hook,
        recovery_wait,
        cancellation_token,
    )
    .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_compact_task_inner(
    sess: Arc<Session>,
    turn_context: Arc<TurnContext>,
    client_session: Option<&mut ModelClientSession>,
    selected_skill_invocations: &[SkillInvocation],
    prefetched_workspace_identity: Option<&Option<crate::git_workspace::WorkspaceEvidenceIdentity>>,
    input: Vec<UserInput>,
    initial_context_injection: InitialContextInjection,
    trigger: CompactionTrigger,
    reason: CompactionReason,
    phase: CompactionPhase,
    emit_error_event: bool,
    run_pre_compact_hook: bool,
    recovery_wait: &mut ResponsesRecoveryWait,
    cancellation_token: &CancellationToken,
) -> CodexResult<()> {
    let compaction_metadata =
        CompactionTurnMetadata::new(trigger, reason, CompactionImplementation::Responses, phase);
    let attempt = CompactionAnalyticsAttempt::begin(
        sess.as_ref(),
        turn_context.as_ref(),
        trigger,
        reason,
        CompactionImplementation::Responses,
        phase,
    )
    .await;
    if run_pre_compact_hook && run_pre_compact_hook_gate(&sess, &turn_context, trigger).await {
        let error = CodexErr::TurnAborted;
        attempt
            .track(
                sess.as_ref(),
                CompactionStatus::Interrupted,
                Some(&error),
                CompactionAnalyticsDetails::default(),
            )
            .await;
        return Err(error);
    }
    let mut analytics_details = CompactionAnalyticsDetails::default();
    let mut compaction_item = ContextCompactionItem::new();
    sess.emit_compaction_started(&turn_context, &compaction_item)
        .await;
    // Keep the large compaction state machine off every enclosing turn and
    // thread-spawn future's stack, including forked child startup.
    let result = Box::pin(run_compact_task_inner_impl(
        Arc::clone(&sess),
        Arc::clone(&turn_context),
        client_session,
        selected_skill_invocations,
        prefetched_workspace_identity,
        input,
        initial_context_injection,
        compaction_metadata,
        &mut analytics_details,
        &mut compaction_item,
        emit_error_event,
        recovery_wait,
        cancellation_token,
    ))
    .await;
    // The inner operation can fail before or after sampling/persistence. Close
    // the item at its owner boundary, including interruption and every `?` exit.
    sess.emit_compaction_completed(
        &turn_context,
        compaction_item,
        result.is_ok(),
    )
    .await;
    if result.is_ok() {
        let warning = EventMsg::Warning(WarningEvent {
            message: "Heads up: Long threads and multiple compactions can cause the model to be less accurate. Start a new thread when possible to keep threads small and targeted.".to_string(),
        });
        sess.send_event(&turn_context, warning).await;
    }
    let status = compaction_status_from_result(&result);
    let codex_error = result.as_ref().err();
    if let Ok(summary) = &result
        && run_post_compact_hook_gate(&sess, &turn_context, trigger, Some(summary)).await
    {
        attempt
            .track(sess.as_ref(), status, codex_error, analytics_details)
            .await;
        return Err(CodexErr::TurnAborted);
    }
    attempt
        .track(sess.as_ref(), status, codex_error, analytics_details)
        .await;
    result.map(|_| ())
}

#[allow(clippy::too_many_arguments)]
async fn run_compact_task_inner_impl(
    sess: Arc<Session>,
    turn_context: Arc<TurnContext>,
    client_session: Option<&mut ModelClientSession>,
    selected_skill_invocations: &[SkillInvocation],
    prefetched_workspace_identity: Option<&Option<crate::git_workspace::WorkspaceEvidenceIdentity>>,
    mut input: Vec<UserInput>,
    initial_context_injection: InitialContextInjection,
    compaction_metadata: CompactionTurnMetadata,
    analytics_details: &mut CompactionAnalyticsDetails,
    compaction_item: &mut ContextCompactionItem,
    emit_error_event: bool,
    recovery_wait: &mut ResponsesRecoveryWait,
    cancellation_token: &CancellationToken,
) -> CodexResult<String> {
    if cancellation_token.is_cancelled() {
        return Err(CodexErr::TurnAborted);
    }
    // Read before history is replaced so the completed item can report the
    // before/after pair rather than only the post-compaction size.
    let tokens_before = sess.get_total_token_usage().await;
    let mut history = sess.clone_history().await;
    let task_items = task_compaction_items(history.raw_items());
    let summary_items = compaction_summary_items(history.raw_items());
    let has_source_observations = summary_items.iter().any(|item| {
        (is_compaction_model_generated_item(item)
            && !matches!(item, ResponseItem::Reasoning { .. }))
            || compaction_output_call_id(item).is_some()
    });
    let (
        mut retained_history,
        retained_image_count,
        omitted_image_count,
        _omitted_user_text,
        omitted_text,
        overflow_omissions,
    ) = build_bounded_input_history(&task_items, false, has_source_observations);
    bound_compaction_tool_outputs(sess.as_ref(), &mut retained_history).await?;
    let omission_receipt_ids = new_omission_receipt_ids(&retained_history, history.raw_items());
    analytics_details.retained_image_count = Some(retained_image_count);
    // A structurally valid summary cannot certify conservation of arbitrary
    // free-text uncertainty. Reuse the existing recovery artifact, retaining
    // the consumed source as well as bounded task-input omissions. This also
    // covers custom prompts; no classifier or extra model request is needed.
    let previous_summary = latest_summary_message(history.raw_items()).map(str::to_string);
    let default_input = input.is_empty()
        || matches!(input.as_slice(), [UserInput::Text { text, text_elements }]
            if text == SUMMARIZATION_PROMPT && text_elements.is_empty());
    let reuse_previous_summary = default_input
        && turn_context.config.compact_prompt.is_none()
        && previous_summary.is_some()
        && can_reuse_previous_summary(history.raw_items());
    // A model-free reuse still carries the previous summary's warning. Standalone
    // notices (including from remote compaction) are context, not user requests.
    let previous_image_omissions = if reuse_previous_summary {
        summary_items
            .iter()
            .rev()
            .find(|item| is_compaction_summary_item(item))
            .and_then(|item| match item {
                ResponseItem::Message { content, .. } => content.iter().find_map(|part| match part {
                    ContentItem::InputText { text } => parse_image_omission_count(text),
                    _ => None,
                }),
                _ => None,
            })
            .unwrap_or(0)
    } else {
        0
    };
    let total_image_omissions = previous_image_omissions
        .saturating_add(inherited_image_omission_count(&task_items))
        .saturating_add(omitted_image_count);
    let image_omission_notice =
        (total_image_omissions > 0).then(|| compaction_image_omission_marker(total_image_omissions));
    let mut compaction_mode = if reuse_previous_summary {
        CompactionMode::Reuse
    } else if turn_context.config.compact_prompt.is_some() {
        CompactionMode::Custom
    } else if previous_summary.is_some() {
        CompactionMode::Incremental
    } else {
        CompactionMode::Full
    };
    // The unread tail is preserved in replacement history, not interpreted by the
    // summarizer. Remove its calls as well so normalization cannot synthesize outputs.
    // Collect recovery pins first, including references that occur only in that tail.
    let artifact_pin_payload = sess
        .compaction_artifact_pins(&history.tool_history_state(), history.raw_items())
        .await?;
    let source_recovery = local_compaction_source_recovery(
        task_items,
        &summary_items,
        has_source_observations || omitted_text || omitted_image_count > 0,
        overflow_omissions,
    );
    let mut generated_summary_recovery = None;
    // Read-only owner snapshot; summary generation never mutates requirement
    // status, and an unobserved later transition cannot authorize retirement.
    let plan_lineage = sess.services.plan_store.snapshot_with_lineage().await
        .map(|(_, lineage)| lineage);
    // Persist source recovery while the existing summary request runs. Both
    // must finish before publishing replacement history; cancellation cannot
    // detach a writer or publish a checkpoint with unavailable source bytes.
    let recovery_cancellation = cancellation_token.child_token();
    let (text_recovery_result, summary_text_result) = tokio::join!(
        async {
            let result = match source_recovery {
                Some(source) => match source.await {
                    Ok(canonical) => persist_compaction_recovery(sess.as_ref(), canonical)
                        .await
                        .map(Some),
                    Err(error) => Err(CodexErr::Fatal(format!(
                        "Compaction source retention failed; original history was retained: {error}"
                    ))),
                },
                None => Ok(None),
            };
            if result.is_err() {
                recovery_cancellation.cancel();
            }
            result
        },
        async {
            let cancellation_token = &recovery_cancellation;
            if reuse_previous_summary {
                let bounded = validated_compaction_summary(
                    previous_summary.as_deref(),
                    "",
                    false,
                    turn_context.config.compact_prompt.is_some(),
                )?;
                generated_summary_recovery =
                    generated_summary_recovery_canonical(previous_summary.as_deref(), "", &bounded);
                Ok(bounded)
            } else {
                let rebase_enabled = turn_context.config.compact_prompt.is_none()
                    && previous_summary
                        .as_deref()
                        .is_some_and(has_compaction_section);
                let mut rebase_sections = if rebase_enabled {
                    compaction_rebase_sections(previous_summary.as_deref().unwrap_or_default())
                } else {
                    Vec::new()
                };
                if !rebase_sections.is_empty() {
                    compaction_mode = CompactionMode::Rebase;
                }
                history.replace(summary_items);
                select_compaction_input(
                    &mut input,
                    previous_summary.as_deref(),
                    turn_context.config.compact_prompt.as_deref(),
                    &rebase_sections,
                );
                // The request keeps the turn's base instructions so it can reuse
                // the session's cached prompt prefix; the summarizer contract
                // travels after the compaction prompt in this trailing input.
                input.push(UserInput::Text {
                    text: COMPACTION_BASE_INSTRUCTIONS.trim().to_string(),
                    text_elements: Vec::new(),
                });
                // Share the sampling request baseline and select the effective
                // effort positionally. Keep the update request-local and ahead
                // of the summary instruction in both local projections.
                let use_continuation = turn_context.config.compact_prompt.is_none();
                let (selected_effort, request_effort) = if use_continuation {
                    sess.compaction_reasoning_efforts(&turn_context).await
                } else {
                    let effort = turn_context.request_reasoning_effort();
                    (effort.clone(), effort)
                };
                crate::client::validate_request_effort_for_model(
                    &turn_context.model_info,
                    selected_effort.as_ref(),
                ).map_err(CodexErr::InvalidRequest)?;
                let effort_update = if use_continuation {
                    Session::compaction_reasoning_effort_update(
                        &turn_context,
                        history.raw_items(),
                        selected_effort.as_ref(),
                        request_effort.as_ref(),
                    )
                } else {
                    None
                };
                let initial_input_for_turn = ResponseItem::from(ResponseInputItem::from(input));
                history.record_items(
                    effort_update.iter().chain([&initial_input_for_turn]),
                    turn_context.model_info.truncation_policy.into(),
                );

                let workspace_identity = prefetched_workspace_identity.cloned().flatten();
                // History stays available for the pinned input below, used only
                // when this exact input cannot fit the model window.
                let turn_input = local_compaction_prompt_items(
                    &history.clone().for_local_compaction_prompt(
                        &turn_context.model_info.input_modalities,
                        workspace_identity.as_ref(),
                        &sess.services.git_workspace,
                    ),
                );
                // Advertise the turn's tool schemas, also part of the cached
                // prefix; the prompt below disables calls to them.
                let step_context = sess.capture_step_context(Arc::clone(&turn_context)).await?;
                let tool_router = crate::session::turn::built_tools(
                    sess.as_ref(),
                    &step_context,
                    selected_skill_invocations,
                    cancellation_token,
                )
                .await?;
                let max_retries = turn_context.provider.info().stream_max_retries();
                // Reuse the turn's live session when compaction runs inside a turn so the warm transport,
                // sticky routing, and websocket incremental-request state carry over instead of forcing a
                // second handshake while the turn's own connection sits idle. A standalone compaction turn
                // has no such session and opens its own, which then publishes normally on drop.
                //
                // The caller reaches this point only after its response stream has closed: `run_turn`
                // compacts from the post-sampling branch, and pre-sampling compaction runs before any
                // stream is opened. Retries inside this compact turn keep sharing the one session.
                let mut owned_client_session = None;
                let client_session = match client_session {
                    Some(client_session) => client_session,
                    None => owned_client_session.insert(sess.services.model_client.new_session()),
                };
                let window_id = sess.current_window_id().await;
                let compaction_metadata = if use_continuation {
                    compaction_metadata.with_retained_effort_updates()
                } else {
                    compaction_metadata
                };
                let responses_metadata = turn_context.turn_metadata_state.to_responses_metadata(
                    sess.installation_id.clone(),
                    window_id,
                    CodexResponsesRequestKind::Compaction(compaction_metadata),
                );

                // Same instructions, schemas and parallel-call setting as the
                // turn's sampling requests; only tool calls are forbidden, as
                // for a terminal continuation.
                let mut prompt = Prompt {
                    input: turn_input.into(),
                    tools: tool_router.model_visible_schemas_for_turn(turn_context.as_ref()),
                    parallel_tool_calls: turn_context.model_info.supports_parallel_tool_calls,
                    tool_calls_disabled: true,
                    base_instructions: Arc::from(
                        crate::session::turn::validation_mode_base_instructions(&turn_context)
                            .await
                            .text
                            .as_str(),
                    ),
                    output_schema: local_compaction_output_schema(
                        turn_context.provider.info().is_openai(),
                        turn_context.config.compact_prompt.is_some(), rebase_enabled,
                    ).map(|schema| Arc::new(crate::client_common::RequestOutputSchema::new(schema, true))),
                    output_schema_strict: true,
                    ..Default::default()
                };
                let source_input_len = prompt.input.len();
                let fit_capture = std::env::var_os("CODEX_KDR_LOCAL_COMPACTION_FIT_CAPTURE").is_some();
                let unformatted_budget = fit_capture.then(|| prompt.budget_tokens_for_input(&prompt.input));
                let mut pin_source = Some(history);
                let mut checkpoint_pins_applied = false;
                if prompt.output_schema.is_some() {
                    let mut input = prompt.input.to_vec();
                    input.push(ResponseItem::from(ResponseInputItem::from(vec![UserInput::Text {
                        text: "Return the checkpoint as the required JSON object. Each named field is the complete body of its checkpoint section, without the outer heading. Preserve the full handoff content and uncertainty; JSON shape does not establish semantic completeness.".into(),
                        text_elements: Vec::new(),
                    }])));
                    prompt.input = input.into();
                }
                turn_context.turn_timing_state.begin_compaction_generation();
                let mut retry_state = ResponsesStreamRetryState::new(max_retries, recovery_wait);
                let mut retried_invalid_summary = false;
                loop {
                    retry_state.check_retry_budget(cancellation_token)?;
                    let complete_budget = fit_capture.then(|| prompt.budget_tokens_for_input(&prompt.input));
                    // Check the prepared request, including format and repair
                    // instructions, before starting another provider attempt.
                    let window = turn_context.model_context_window();
                    let mut initial_admission = None;
                    let mut admission = None;
                    if let Some(limit) = window {
                        let mut estimates = crate::session::turn::prompt_token_estimates(
                            sess.as_ref(), turn_context.as_ref(), &prompt,
                        ).await;
                        initial_admission = Some(estimates);
                        // Keep exact inputs when they fit. Otherwise try recovery
                        // pins, which preserve access to the exact archived outputs.
                        if estimates.calibrated_tokens >= limit
                            && let Some(history) = pin_source.take()
                        {
                            let mut pinned_input = local_compaction_prompt_items(
                                &history.for_local_compaction_prompt_with_checkpoint_pins(
                                    &turn_context.model_info.input_modalities,
                                    workspace_identity.as_ref(),
                                    &sess.services.git_workspace,
                                ),
                            );
                            pinned_input.extend(prompt.input.iter().skip(source_input_len).cloned());
                            if pinned_input.as_slice() != prompt.input.as_ref() {
                                prompt.input = pinned_input.into();
                                checkpoint_pins_applied = true;
                                estimates = crate::session::turn::prompt_token_estimates(
                                    sess.as_ref(), turn_context.as_ref(), &prompt,
                                ).await;
                            }
                        }
                        admission = Some(estimates);
                    }
                    let refused = admission.as_ref().zip(window)
                        .is_some_and(|(estimates, window)| estimates.calibrated_tokens >= window);
                    tracing::info!(
                        event.name = "codex.compaction.fit_decision",
                        implementation = "local",
                        thread_id = %sess.thread_id,
                        turn_id = %turn_context.sub_id,
                        context_window = ?window,
                        initial_local_tokens = ?initial_admission.map(|estimates| estimates.local_tokens),
                        initial_calibrated_tokens = ?initial_admission.map(|estimates| estimates.calibrated_tokens),
                        final_local_tokens = ?admission.map(|estimates| estimates.local_tokens),
                        final_calibrated_tokens = ?admission.map(|estimates| estimates.calibrated_tokens),
                        checkpoint_pins_applied,
                        repair = retried_invalid_summary,
                        decision = if refused { "refused" } else if window.is_some() { "fit" } else { "unchecked" },
                        "local compaction request fit evaluated"
                    );
                    if fit_capture {
                        tracing::info!(
                            unformatted_budget = ?unformatted_budget,
                            complete_budget = ?complete_budget,
                            dispatch_budget = prompt.budget_tokens_for_input(&prompt.input),
                            context_window = ?window,
                            admission_local_tokens = ?admission.as_ref().map(|estimates| estimates.local_tokens),
                            calibrated_tokens = ?admission.as_ref().map(|estimates| estimates.calibrated_tokens),
                            refused,
                            pins_used = pin_source.is_none(),
                            repair = retried_invalid_summary,
                            "local_compaction_fit_capture"
                        );
                    }
                    if refused {
                        sess.set_total_tokens_full(turn_context.as_ref()).await;
                        return Err(CodexErr::ContextWindowExceeded);
                    }
                    retry_state.begin_attempt(&turn_context, ResponsesStreamRequest::LocalCompaction);
                    let attempt_result = drain_to_completed(
                        &sess,
                        turn_context.as_ref(),
                        &mut *client_session,
                        &responses_metadata,
                        &prompt,
                        request_effort.as_ref(),
                        cancellation_token,
                    )
                    .await;

                    match attempt_result {
                        Ok(output) => {
                            if let Some(usage) = output.token_usage.as_ref() {
                                analytics_details.record_compaction_receipt(usage);
                            }
                            sess.record_compaction_token_usage(
                                turn_context.as_ref(),
                                output.token_usage.as_ref(),
                                output.attempt_identity.as_ref(),
                            )
                            .await?;
                            let summary_raw = output.summary.unwrap_or_default();
                            let normalized = if prompt.output_schema.is_some() {
                                render_structured_compaction_summary(&summary_raw)
                            } else {
                                Ok(summary_raw.clone())
                            };
                            let validated = normalized.and_then(|summary_suffix| if rebase_enabled {
                                rebased_compaction_summary(
                                    previous_summary.as_deref().unwrap_or_default(),
                                    &summary_suffix,
                                    &rebase_sections,
                                    /*bound_overflow*/ retried_invalid_summary,
                                    plan_lineage.as_ref(),
                                )
                            } else {
                                validated_compaction_summary(
                                    previous_summary.as_deref(),
                                    &summary_suffix,
                                    true,
                                    turn_context.config.compact_prompt.is_some(),
                                )
                            });
                            match validated {
                                Ok(summary_text) => {
                                    generated_summary_recovery =
                                        generated_summary_recovery_canonical(
                                            previous_summary.as_deref(),
                                            &summary_raw,
                                            &summary_text,
                                        );
                                    // Even valid summarizer output remains tentative until
                                    // replacement history commits. Its summary is published
                                    // only in that checkpoint, never as ordinary conversation.
                                    break Ok(summary_text);
                                }
                                Err(error) if !retried_invalid_summary => {
                                    // Keep rejected output out of durable and live history. Give the
                                    // model one corrective attempt, without replaying an unbounded
                                    // malformed answer into the already-full compaction request.
                                    retried_invalid_summary = true;
                                    if rebase_enabled {
                                        rebase_sections = (0..COMPACTION_SECTIONS.len()).collect();
                                        compaction_mode = CompactionMode::Rebase;
                                    }
                                    let correction = ResponseItem::from(ResponseInputItem::from(
                                        vec![UserInput::Text {
                                            text: format!(
                                                "The previous compaction handoff was rejected: {error}. Regenerate the handoff with every required checkpoint section and a non-empty body for each section.{}",
                                                compaction_rebase_prompt(&rebase_sections)
                                            ),
                                            text_elements: Vec::new(),
                                        }],
                                    ));
                                    let mut corrected_input = prompt.input.to_vec();
                                    corrected_input.push(correction);
                                    prompt.input = corrected_input.into();
                                    // A completed answer followed by a corrected prompt is a
                                    // new semantic generation, not transport recovery. Keep
                                    // retry_state intact: its budget spans this whole operation.
                                    turn_context
                                        .turn_timing_state
                                        .begin_compaction_repair_generation();
                                }
                                Err(error) => break Err(error),
                            }
                        }
                        Err(err @ (CodexErr::Interrupted | CodexErr::TurnAborted)) => {
                            return Err(err);
                        }
                        Err(e @ CodexErr::ContextWindowExceeded) => {
                            sess.set_total_tokens_full(turn_context.as_ref()).await;
                            return Err(e);
                        }
                        Err(e) if !e.is_retryable() => {
                            return Err(e);
                        }
                        Err(e) => {
                            handle_retryable_response_stream_error(
                                &mut retry_state,
                                max_retries,
                                e,
                                &mut *client_session,
                                sess.as_ref(),
                                turn_context.as_ref(),
                                ResponsesStreamRequest::LocalCompaction,
                                cancellation_token,
                            )
                            .await?;
                            turn_context.turn_timing_state.record_model_retry();
                        }
                    }
                }
            }
        }
    );
    let text_recovery_sidecar = match text_recovery_result {
        Ok(sidecar) => sidecar,
        Err(error) => {
            sess.track_turn_codex_error(turn_context.as_ref(), &error);
            if emit_error_event {
                sess.send_event(&turn_context, EventMsg::Error(error.to_error_event(None)))
                    .await;
            }
            return Err(error);
        }
    };
    let summary_text = match summary_text_result {
        Ok(summary_text) => summary_text,
        Err(error @ (CodexErr::Interrupted | CodexErr::TurnAborted)) => return Err(error),
        Err(error) => {
            sess.track_turn_codex_error(turn_context.as_ref(), &error);
            if emit_error_event {
                let event = EventMsg::Error(error.to_error_event(/*message_prefix*/ None));
                sess.send_event(&turn_context, event).await;
            }
            return Err(error);
        }
    };
    // A generated summary does not expire original constraints. Keep the bounded
    // exact task input and unconsumed tail in source order alongside the handoff.
    let mut summary_item =
        compaction_summary_item_with_artifact_pins(summary_text.clone(), artifact_pin_payload);
    // The notice describes retained inputs, not a checkpoint section or part
    // of its budget. Keep it visible on the same message as other sidecars.
    if let Some(text) = image_omission_notice
        && let ResponseItem::Message { content, .. } = &mut summary_item
    {
        content.push(ContentItem::InputText { text });
    }
    if let Some(text) = text_recovery_sidecar {
        // Source custody is separate from the generated summary, including
        // when a later compaction drops or rewrites that summary.
        install_text_recovery_sidecar(&mut retained_history, text, &omission_receipt_ids)?;
    }
    if let Some(canonical) = generated_summary_recovery {
        let text = persist_compaction_recovery(sess.as_ref(), canonical).await?;
        if let ResponseItem::Message { content, .. } = &mut summary_item {
            content.push(ContentItem::InputText { text });
        }
    }
    // Keep the derived handoff before exact task input. Inserting at the start
    // cannot split a pending call/output pair or duplicate the user's request.
    summary_item.set_turn_id_if_missing(&turn_context.sub_id);
    retained_history.insert(0, summary_item);
    let mut new_history = retained_history;
    let (initial_context, world_state_baseline, fragment_digests) =
        build_compaction_initial_context(
            sess.as_ref(),
            turn_context.as_ref(),
            &initial_context_injection,
        )
        .await;
    if !has_authoritative_task_state_context(&initial_context)
        && let Some(plan) = retained_plan_context(sess.as_ref()).await?
    {
        new_history.push(plan);
    }
    if !initial_context.is_empty() {
        new_history = insert_compaction_initial_context(
            new_history,
            initial_context,
            &initial_context_injection,
        );
    }
    let reference_context_item = match &initial_context_injection {
        InitialContextInjection::AtStart(_) => {
            Some(turn_context.to_turn_context_item_async().await)
        }
    };
    let compacted_item = CompactedItem {
        message: summary_text.clone(),
        // Persist the exact new eviction shape. Older records with `None` still use the legacy
        // reconstruction path that retained raw user messages.
        replacement_history: Some(new_history.clone()),
        provenance: None,
        // The ordered history commit assigns and publishes the next window.
        window_number: None,
        first_window_id: None,
        previous_window_id: None,
        window_id: None,
    };
    if cancellation_token.is_cancelled() {
        return Err(CodexErr::TurnAborted);
    }
    sess.replace_compacted_history(
        &turn_context,
        new_history,
        reference_context_item,
        world_state_baseline,
        fragment_digests,
        compacted_item,
        CompactionOperation {
            mode: compaction_mode,
            request: serde_json::to_value(compaction_metadata).map_err(|error| {
                CodexErr::Fatal(format!("failed to encode compaction operation: {error}"))
            })?,
        },
    )
    .await?;
    sess.recompute_token_usage(&turn_context).await;

    // Report what the replacement actually dropped. These values are already
    // computed above for analytics; carrying them on the completed item is what
    // lets a client say more than "context compacted".
    compaction_item.tokens_before = analytics_details
        .active_context_tokens_before
        .or(Some(tokens_before));
    compaction_item.tokens_after = Some(sess.get_total_token_usage().await);
    compaction_item.omitted_image_count = Some(omitted_image_count);
    compaction_item.retained_image_count = Some(retained_image_count);
    compaction_item.omitted_text = Some(omitted_text);
    Ok(summary_text)
}


/// Selected System skills are retained exactly in the checkpoint, not
/// activated as instructions to the local summarizer, and startup envelopes
/// stay out so the summary does not absorb them. Current stable context keeps
/// its source order, as sampling sends it: regrouping it ahead of history
/// rewrote the request from its first item and forfeited the session's cached
/// prompt prefix. Pressure-retirement audit records stay in canonical history;
/// the summarizer sees the actual outputs (or their recovery pins) instead.
fn local_compaction_prompt_items(turn_input: &[ResponseItem]) -> Vec<ResponseItem> {
    strip_compaction_startup_envelopes(
        turn_input
            .iter()
            .filter(|item| {
                if let ResponseItem::Message { role, content, .. } = item
                    && role == "developer"
                    && let [ContentItem::InputText { text }] = content.as_slice()
                    && crate::tool_history::is_pressure_retirement_checkpoint_text(text)
                {
                    return false;
                }
                !matches!(item, ResponseItem::Message { role, .. } if role == "system")
                    || !crate::stable_context::is_trusted_selected_skill_item(item)
            })
            .cloned()
            .collect::<Vec<_>>(),
    )
}

struct LocalCompactionOutput {
    summary: Option<String>,
    token_usage: Option<TokenUsage>,
    attempt_identity: Option<ResponseAttemptIdentity>,
}

async fn drain_to_completed(
    sess: &Session,
    turn_context: &TurnContext,
    client_session: &mut ModelClientSession,
    responses_metadata: &CodexResponsesMetadata,
    prompt: &Prompt,
    request_effort: Option<&ReasoningEffort>,
    cancellation_token: &CancellationToken,
) -> CodexResult<LocalCompactionOutput> {
    client_session.set_turn_timing(Arc::clone(&turn_context.turn_timing_state));
    client_session.set_startup_timing(Arc::clone(&sess.startup_timing));
    let model_request_timing_guard = turn_context.turn_timing_state.begin_model_request_wait();
    let stream_result = tokio::select! {
        _ = cancellation_token.cancelled() => return Err(CodexErr::TurnAborted),
        result = async {
            let service_tier = crate::session::turn::service_tier_for_sampling(sess, turn_context).await;
            client_session.stream(
            prompt,
            &turn_context.model_info,
            &turn_context.session_telemetry,
            request_effort.cloned(),
            codex_protocol::config_types::ReasoningSummary::None,
            service_tier,
            responses_metadata,
            ).await
        } => result,
    };
    drop(model_request_timing_guard);
    sess.bind_rate_limit_account(turn_context, client_session.dispatched_account().cloned())
        .await;
    if let Err(CodexErr::UsageLimitReached(error)) = &stream_result
        && let Some(snapshot) = error.rate_limits.as_deref()
    {
        sess.update_rate_limits(turn_context, snapshot.clone()).await;
    }
    let mut stream = stream_result?;
    let attempt_identity = stream.attempt_identity().cloned();
    let mut summary = None;
    let mut model_stream_processing_handoff: Option<crate::turn_timing::TurnTimingGuard> = None;
    loop {
        let model_stream_wait_timing_guard =
            turn_context.turn_timing_state.begin_model_stream_wait();
        // Hand off between the wait and processing guards without a gap, so each
        // streamed event does not record a separate orchestration interval.
        drop(model_stream_processing_handoff.take());
        let maybe_event = tokio::select! {
            _ = cancellation_token.cancelled() => return Err(CodexErr::TurnAborted),
            event = stream.next() => event,
        };
        let Some(event) = maybe_event else {
            return Err(CodexErr::Stream(
                "stream closed before response.completed".into(),
                None,
            ));
        };
        let event = match event {
            Ok(event) => event,
            Err(error) => {
                drop(model_stream_wait_timing_guard);
                if let Some(token_usage) = error.terminal_usage() {
                    turn_context
                        .turn_timing_state
                        .record_generation_token_usage(token_usage.as_ref());
                    if let Some(usage) = token_usage.as_ref() {
                        sess.record_compaction_token_usage(
                            turn_context,
                            Some(usage),
                            attempt_identity.as_ref(),
                        )
                        .await?;
                    }
                }
                let error = error.into_response_error();
                if let CodexErr::UsageLimitReached(limit) = &error
                    && let Some(snapshot) = limit.rate_limits.as_deref()
                {
                    sess.update_rate_limits(turn_context, snapshot.clone()).await;
                }
                return Err(error);
            }
        };
        model_stream_processing_handoff = turn_context
            .turn_timing_state
            .begin_model_stream_processing(&event);
        drop(model_stream_wait_timing_guard);
        if let ResponseEvent::Completed { token_usage, .. } = &event {
            // Give the compaction request its completion time and usage in the
            // turn timing record, as remote compaction does.
            turn_context
                .turn_timing_state
                .record_response_event_milestones(&event);
            turn_context
                .turn_timing_state
                .record_generation_token_usage(token_usage.as_ref());
        }
        match event {
            ResponseEvent::OutputItemDone(item) => {
                if let Some(message) =
                    crate::stream_events_utils::last_assistant_message_from_item(&item, false)
                {
                    summary = Some(message);
                }
            }
            ResponseEvent::RateLimits(snapshot) => {
                sess.update_rate_limits(turn_context, snapshot).await;
            }
            ResponseEvent::Completed { token_usage, .. } => {
                return Ok(LocalCompactionOutput {
                    summary,
                    token_usage,
                    attempt_identity,
                });
            }
            _ => continue,
        }
    }
}

