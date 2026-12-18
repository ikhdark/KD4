//! Inspect and record owned input while preserving replay and pending-input custody.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use codex_analytics::TurnResolvedConfigFact;
use codex_analytics::TurnSubmissionType;
use codex_async_utils::OrCancelExt;
use codex_protocol::config_types::ServiceTier;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::EventMsg;
use codex_protocol::user_input::UserInput;
use tokio_util::sync::CancellationToken;

use crate::hook_runtime::emit_hook_stop_reason;
use crate::hook_runtime::inspect_pending_input;
use crate::hook_runtime::prepare_additional_context_items;
use crate::hook_runtime::record_pending_input;
use crate::session::TurnInput;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::stream_events_utils::TurnItemContributorPolicy;
use crate::stream_events_utils::handle_non_tool_response_item;
use crate::tasks::TurnTaskResult;

pub(super) async fn finish_stopped_session_start(
    sess: &Session,
    turn_context: &TurnContext,
    input: Vec<TurnInput>,
) -> TurnTaskResult {
    // Retained input is not permission to bypass a supported startup-hook stop.
    // Only a new explicit submission may release this session-level fence.
    sess.session_start_suspended.store(true, Ordering::Release);
    let owned = if let Some(state) = sess
        .input_queue
        .turn_state_for_sub_id(&sess.active_turn, &turn_context.sub_id)
        .await
    {
        !state.lock().await.input_in_flight.is_empty()
    } else {
        false
    };
    // Installed startup already has a recovery copy. Direct/test callers do
    // not, so preserve their prior transfer behavior without duplicating it.
    if !owned {
        sess.input_queue
            .restore_transferred_startup_input(input)
            .await;
    }
    sess.send_event(turn_context, EventMsg::Error(codex_protocol::protocol::ErrorEvent {
        message: "SessionStart hook suspended this turn. Accepted input is retained; a new explicit submission is required to resume it.".to_string(),
        codex_error_info: Some(codex_protocol::protocol::CodexErrorInfo::Other),
    })).await;
    TurnTaskResult {
        defer_pending_input: true,
        ..TurnTaskResult::default()
    }
}

pub(super) async fn finish_opened_remote_project(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    input: &[TurnInput],
) -> CodexResult<TurnTaskResult> {
    record_inspected_inputs(sess, turn_context, input).await?;
    let text = format!(
        "Opened {}. Continue here. The phone's Projects list groups recent chats by folder, so older folders can drop off. To reopen one, send /project followed by its path in a new chat.",
        turn_context.cwd().display()
    );
    let message = ResponseItem::Message {
        id: None,
        role: "assistant".into(),
        content: vec![ContentItem::OutputText { text: text.clone() }],
        phase: Some(codex_protocol::models::MessagePhase::FinalAnswer),
        internal_chat_message_metadata_passthrough: None,
    };
    let item = handle_non_tool_response_item(
        sess,
        TurnItemContributorPolicy::Run(turn_context.extension_data.as_ref()),
        &message,
    )
    .await
    .ok_or_else(|| CodexErr::Fatal("Could not display the opened project".into()))?;
    sess.record_conversation_items(turn_context, &[message]).await?;
    sess.emit_turn_item_started(turn_context, &item).await;
    crate::stream_events_utils::emit_finalized_assistant_text_replay(sess, turn_context, &item).await;
    sess.emit_turn_item_completed(turn_context, item).await;
    Ok(TurnTaskResult {
        last_agent_message: Some(text),
        defer_pending_input: true,
        ..TurnTaskResult::default()
    })
}

pub(super) struct RecordedInputOutcome {
    pub(super) should_stop: bool,
    pub(super) accepted_context_input: bool,
    pub(super) instructions_changed: bool,
    pub(super) renews_generation_budget: bool,
}

/// Extraction and recorder registration share the expected active-task lock.
#[expect(
    clippy::await_holding_invalid_type,
    reason = "input transfer and recorder enrollment must be atomic with terminal claim"
)]
pub(super) async fn drain_and_record_pending_inputs(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    initial_mailbox_only: bool,
    initial_input: &[TurnInput],
) -> CodexResult<RecordedInputOutcome> {
    let completion = {
        let mut active = sess.active_turn.lock().await;
        let active = active
            .as_mut()
            .filter(|active| {
                active
                    .task
                    .as_ref()
                    .is_some_and(|task| task.turn_context.sub_id == turn_context.sub_id)
            })
            .ok_or(CodexErr::TurnAborted)?;
        let state = Arc::clone(&active.turn_state);
        let task = active.task.as_mut().ok_or(CodexErr::TurnAborted)?;
        let input = if initial_mailbox_only {
            sess.input_queue
                .take_initial_mailbox_for_state(Some(&state), initial_input, true)
                .await
        } else {
            sess.input_queue
                .take_pending_for_state(Some(&state), true)
                .await
        };
        if input.is_empty() {
            return Ok(RecordedInputOutcome {
                should_stop: false,
                accepted_context_input: false,
                instructions_changed: false,
                renews_generation_budget: false,
            });
        }
        let owner = Arc::clone(sess);
        let turn = Arc::clone(turn_context);
        let batch = input;
        let cancellation = task.auxiliary_cancellation_token.child_token();
        let (sent, completion) = tokio::sync::oneshot::channel();
        task.auxiliary_tasks.spawn(async move {
            let result =
                inspect_and_record_owned_input(&owner, &turn, batch, &cancellation, Some(state))
                    .await;
            let _ = sent.send(result);
        });
        completion
    };
    let recorded = completion
        .await
        .map_err(|error| CodexErr::Fatal(format!("pending input recorder failed: {error}")))??;
    Ok(recorded)
}

/// The per-turn owner keeps the uncommitted suffix available to its finalizer.
async fn inspect_and_record_owned_input(
    owner: &Arc<Session>,
    turn: &Arc<TurnContext>,
    input: Vec<TurnInput>,
    cancellation: &CancellationToken,
    state: Option<Arc<tokio::sync::Mutex<crate::state::TurnState>>>,
) -> CodexResult<RecordedInputOutcome> {
    let inspected = inspect_inputs(owner, turn, &input)
        .or_cancel(cancellation)
        .await
        .map_err(|_| CodexErr::TurnAborted)??;
    if cancellation.is_cancelled() {
        return Err(CodexErr::TurnAborted);
    }
    if let Some(state) = &state {
        let replay = super::super::InFlightTurnInput::inspected(&inspected.items);
        state.lock().await.input_in_flight = replay;
    }
    for (index, item) in inspected.items.iter().enumerate() {
        if cancellation.is_cancelled() {
            return Err(CodexErr::TurnAborted);
        }
        // Accepted appends keep their existing ordered commit owner. Never
        // restore a committed prefix when only its sampling waiter is dropped.
        if let Err(error) = record_pending_input(owner, turn, item.clone(), Vec::new(), true).await {
            if state.is_none() {
                owner
                    .input_queue
                    .restore_transferred_startup_input(inspected.items[index..].to_vec())
                    .await;
            }
            return Err(CodexErr::from(error));
        }
        if let Some(state) = &state {
            state.lock().await.input_in_flight.acknowledge_front();
        }
    }
    Ok(inspected.outcome)
}


fn resets_turn_execution(input: &TurnInput) -> bool {
    match input {
        TurnInput::UserInput { content, .. } => !content.is_empty(),
        TurnInput::ResponseItem(_)
        | TurnInput::InterAgentCommunication(_)
        | TurnInput::AdditionalContext { .. } => true,
        TurnInput::InternalResponseItem(_) => false,
    }
}

/// New instructions renew the turn's generation budget: user input, steering,
/// and mail from the agent's own owner. Reports from children or peers only
/// add context; if they renewed it, a coordinator receiving a stream of child
/// results would never reach the forced synthesis.
fn renews_generation_budget(input: &TurnInput) -> bool {
    match input {
        TurnInput::InterAgentCommunication(mail) => mail
            .recipient
            .as_str()
            .strip_prefix(mail.author.as_str())
            .is_some_and(|descendant| descendant.starts_with('/')),
        input => resets_turn_execution(input),
    }
}

pub(super) struct InspectedInputs {
    pub(super) items: Vec<TurnInput>,
    pub(super) outcome: RecordedInputOutcome,
}

pub(super) async fn record_inspected_inputs(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    input: &[TurnInput],
) -> CodexResult<()> {
    for item in input {
        record_pending_input(sess, turn_context, item.clone(), Vec::new(), false).await?;
        if let Some(state) = sess
            .input_queue
            .turn_state_for_sub_id(&sess.active_turn, &turn_context.sub_id)
            .await
        {
            let mut state = state.lock().await;
            if state.input_in_flight.front() == Some(item) {
                state.input_in_flight.acknowledge_front();
            }
        }
    }
    Ok(())
}

pub(super) async fn inspect_inputs(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    input: &[TurnInput],
) -> CodexResult<InspectedInputs> {
    let mut items = Vec::new();
    let mut blocked_input = false;
    let mut accepted_context_input = false;
    let mut renews_budget = false;
    for (index, input_item) in input.iter().enumerate() {
        // Admission pairs each supplied snapshot with the following prompt.
        // Inspect them as one submission: a rejected prompt cannot leave its
        // automatic (even empty/unchanged) context carrier as accepted work.
        if matches!(input_item, TurnInput::AdditionalContext { .. })
            && matches!(input.get(index + 1), Some(TurnInput::UserInput { .. }))
        {
            continue;
        }
        if let TurnInput::InterAgentCommunication(mail) = input_item
            && !sess.inspect_inter_agent_followup(turn_context, mail).await?
        {
            continue;
        }
        let hook_outcome = inspect_pending_input(sess, turn_context, input_item).await;
        if hook_outcome.should_stop {
            if let TurnInput::UserInput { identity, .. } = input_item
                && let Some(receipt) = identity.accepted_receipt()
            {
                // Rejection is a durable disposition, not runnable recovery.
                sess.complete_accepted_input_receipt(receipt).await?;
            }
            blocked_input = true;
            emit_hook_stop_reason(
                sess,
                turn_context,
                "UserPromptSubmit",
                hook_outcome.stop_reason.as_deref(),
            )
            .await;
        } else {
            if matches!(input_item, TurnInput::UserInput { .. })
                && let Some(context @ TurnInput::AdditionalContext { .. }) = index.checked_sub(1).and_then(|index| input.get(index))
            {
                items.push(context.clone());
            }
            let effective_input = match input_item {
                TurnInput::AdditionalContext { values, .. } => !sess.state.lock().await.additional_context.is_current(values),
                _ => resets_turn_execution(input_item),
            };
            if effective_input {
                accepted_context_input = true;
            }
            renews_budget |= effective_input && renews_generation_budget(input_item);
            if let TurnInput::UserInput { content, .. } = input_item {
                // Prompt telemetry can carry the full text, so emit it only after the
                // UserPromptSubmit inspection accepts it (upstream #8c7affbe).
                turn_context.session_telemetry.user_prompt(content);
            }
            items.push(input_item.clone());
        }
        items.extend(
            prepare_additional_context_items(sess, turn_context, hook_outcome.additional_contexts)
                .await
                .into_iter()
                .map(TurnInput::InternalResponseItem),
        );
    }
    Ok(InspectedInputs {
        items,
        outcome: RecordedInputOutcome {
            should_stop: blocked_input && !accepted_context_input,
            accepted_context_input,
            // Owner/ancestor instructions and user/context steering reset
            // passive evidence; reports still invalidate completion and caches.
            instructions_changed: renews_budget,
            renews_generation_budget: renews_budget,
        },
    })
}

#[tracing::instrument(
    target = "codex_core::session::turn",
    level = "trace",
    skip_all,
    fields(input_count = input.len())
)]
pub(super) async fn track_turn_resolved_config_analytics(
    sess: &Session,
    turn_context: &TurnContext,
    input: &[TurnInput],
) {
    let (thread_config, is_first_turn) = {
        let mut state = sess.state.lock().await;
        (
            state.session_configuration.thread_config_snapshot(),
            state.take_next_turn_is_first(),
        )
    };
    sess.services
        .analytics_events_client
        .track_turn_resolved_config(TurnResolvedConfigFact {
            turn_id: turn_context.sub_id.clone(),
            thread_id: sess.thread_id.to_string(),
            num_input_images: input
                .iter()
                .filter_map(|item| match item {
                    TurnInput::UserInput { content, .. } => Some(content.as_slice()),
                    TurnInput::ResponseItem(_)
                    | TurnInput::AdditionalContext { .. }
                    | TurnInput::InternalResponseItem(_)
                    | TurnInput::InterAgentCommunication(_) => None,
                })
                .flatten()
                .filter(|item| {
                    matches!(item, UserInput::Image { .. } | UserInput::LocalImage { .. })
                })
                .count(),
            submission_type: Some(turn_submission_type(input)),
            session_source: thread_config.session_source,
            model: turn_context.model_info.slug.clone(),
            model_provider: codex_model_provider_info::OPENAI_PROVIDER_ID.to_owned(),
            permission_profile: turn_context.permission_profile(),
            permission_profile_cwd: turn_context.cwd().to_path_buf(),
            reasoning_effort: turn_context.current_reasoning_effort(),
            reasoning_summary: Some(turn_context.reasoning_summary),
            service_tier: turn_context
                .config
                .service_tier
                .as_deref()
                .and_then(ServiceTier::from_request_value),
            approval_policy: turn_context.approval_policy.value(),
            sandbox_network_access: turn_context.network_sandbox_policy().is_enabled(),
            personality: turn_context.personality,
            workspace_kind: turn_context.turn_metadata_state.workspace_kind(),
            is_first_turn,
        });
}

fn turn_submission_type(input: &[TurnInput]) -> TurnSubmissionType {
    if input.is_empty() {
        TurnSubmissionType::Queued
    } else {
        TurnSubmissionType::Default
    }
}
