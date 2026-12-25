//! Inspect and record owned input while preserving replay and pending-input custody.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use codex_async_utils::OrCancelExt;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::EventMsg;
use tokio_util::sync::CancellationToken;

use crate::hook_runtime::emit_hook_stop_reason;
use crate::hook_runtime::inspect_pending_input;
use crate::hook_runtime::prepare_additional_context_items;
use crate::session::TurnInput;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tasks::TurnTaskResult;
use crate::hook_runtime::run_pending_session_start_hooks;

use super::opened_project::OpenedRemoteProject;
use super::opened_project::finish_opened_remote_project;

async fn finish_stopped_session_start(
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

#[derive(Default)]
pub(super) struct RecordedInputOutcome {
    pub(super) should_stop: bool,
    pub(super) accepted_context_input: bool,
    pub(super) instructions_changed: bool,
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
            return Ok(RecordedInputOutcome::default());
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
    let inspected = inspect_inputs(owner, turn, &input, state.as_deref())
        .or_cancel(cancellation)
        .await
        .map_err(|_| CodexErr::TurnAborted)??;
    if cancellation.is_cancelled() {
        return Err(CodexErr::TurnAborted);
    }
    if let Some(state) = &state {
        let replay = super::super::InFlightTurnInput::inspected(&inspected.items, &inspected.prompt_context);
        state.lock().await.input_in_flight = replay;
    }
    record_inspected_batch(owner, turn, &inspected.items, state.as_deref(), Some(cancellation)).await?;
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
        TurnInput::InterAgentCommunication(mail) => crate::context::WorkflowCheckpoint::is_owner_instruction(
            mail.author.as_str(), mail.recipient.as_str(),
        ),
        input => resets_turn_execution(input),
    }
}

struct InspectedInputs {
    pub(super) items: Vec<TurnInput>,
    pub(super) prompt_context: std::collections::HashSet<usize>,
    pub(super) outcome: RecordedInputOutcome,
}

pub(super) async fn record_inspected_inputs(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    input: &[TurnInput],
) -> CodexResult<()> {
    let state = sess.input_queue.turn_state_for_sub_id(&sess.active_turn, &turn_context.sub_id).await;
    record_inspected_batch(sess, turn_context, input, state.as_deref(), None).await
}

type InputState = tokio::sync::Mutex<crate::state::TurnState>;

/// Both startup and steering must prepare a required image before recording
/// its paired context. Only an invalid source rejects the admission; storage
/// and transient preparation failures retain the uncommitted suffix.
async fn record_inspected_batch(
    sess: &Arc<Session>,
    turn: &Arc<TurnContext>,
    mut input: &[TurnInput],
    state: Option<&InputState>,
    steering: Option<&CancellationToken>,
) -> CodexResult<()> {
    while let Some(first) = input.first() {
        if steering.is_some_and(CancellationToken::is_cancelled) {
            return Err(CodexErr::TurnAborted);
        }
        let (item, context, count) = match input {
            [TurnInput::AdditionalContext { values, .. }, user @ TurnInput::UserInput { .. }, ..] =>
                (user, Some(values), 2),
            _ => (first, None, 1),
        };
        let result = match item {
            TurnInput::UserInput { content, identity, .. } => {
                if item.is_cancelled_start() { return Err(CodexErr::TurnAborted); }
                let projected = sess.preserve_input_attachments(content.clone()).await?;
                let response = match sess.response_item_from_user_input(projected.clone()).await {
                    Ok(response) => response,
                    Err(error) if matches!(error.kind(),
                        std::io::ErrorKind::InvalidInput | std::io::ErrorKind::InvalidData | std::io::ErrorKind::NotFound) =>
                    {
                        if let Some(state) = state {
                            state.lock().await.input_in_flight.reject_prompt(input, count - 1);
                        }
                        sess.reject_input(identity).await?;
                        return Err(CodexErr::InvalidRequest(error.to_string()));
                    }
                    Err(error) => return Err(error.into()),
                };
                if item.is_cancelled_start() { return Err(CodexErr::TurnAborted); }
                if let Some(values) = context {
                    sess.record_additional_context_snapshot(turn, values.clone()).await?;
                }
                sess.record_user_prompt_and_emit_turn_item(
                    turn, &projected, response, identity.clone(), steering.is_some(),
                ).await
            }
            TurnInput::AdditionalContext { values, .. } =>
                sess.record_additional_context_snapshot(turn, values.clone()).await,
            TurnInput::ResponseItem(item) | TurnInput::InternalResponseItem(item) =>
                sess.record_conversation_items_ordered(turn, std::slice::from_ref(item)).await,
            TurnInput::InterAgentCommunication(mail) =>
                sess.record_inter_agent_communication(turn, mail.clone()).await,
        };
        if let Err(error) = result {
            if state.is_none() && steering.is_some() {
                sess.input_queue.restore_transferred_startup_input(input.to_vec()).await;
            }
            return Err(error.into());
        }
        // Use the same committed steering identity as the durable prompt owner.
        // Rejected prompts, automatic context and agent mail are not user corrections.
        if let TurnInput::UserInput { content, identity, .. } = item
            && !content.is_empty()
            && !turn.session_source.is_non_root_agent()
        {
            turn.interventions.user_input(
                std::time::Instant::now(),
                steering.is_some() || identity.is_receipted_steering(),
            );
        }
        if let Some(state) = state {
            let mut state = state.lock().await;
            for item in &input[..count] {
                if state.input_in_flight.front() == Some(item) {
                    state.input_in_flight.acknowledge_front();
                }
            }
        }
        input = &input[count..];
    }
    Ok(())
}

async fn inspect_inputs(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    input: &[TurnInput],
    state: Option<&InputState>,
) -> CodexResult<InspectedInputs> {
    let mut items = Vec::new();
    let mut prompt_context = std::collections::HashSet::new();
    let mut blocked_input = false;
    let mut accepted_context_input = false;
    let mut renews_budget = false;
    for (index, input_item) in input.iter().enumerate() {
        // Admission pairs each supplied snapshot with the following prompt.
        // Inspect them as one submission: a rejected prompt cannot leave its
        // automatic (even empty/unchanged) context carrier as accepted work.
        if input_item.is_cancelled_start() { continue; }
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
        if input_item.is_cancelled_start() { continue; }
        if hook_outcome.should_stop {
            if let TurnInput::UserInput { identity, .. } = input_item {
                // Remove the exact occurrence before any later await can fail.
                if let Some(state) = state {
                    state.lock().await.input_in_flight.reject_prompt(input, index);
                }
                sess.reject_input(identity).await?;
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
            let start = items.len();
            items.extend(
                prepare_additional_context_items(sess, turn_context, hook_outcome.additional_contexts)
                    .await
                    .into_iter()
                    .map(TurnInput::InternalResponseItem),
            );
            prompt_context.extend(start..items.len());
        }
    }
    Ok(InspectedInputs {
        items,
        prompt_context,
        outcome: RecordedInputOutcome {
            should_stop: blocked_input && !accepted_context_input,
            accepted_context_input,
            // Owner/ancestor instructions and user/context steering renew the generation
            // budget and reset passive evidence. Reports only invalidate completion and caches.
            instructions_changed: renews_budget,
        },
    })
}

#[allow(clippy::large_enum_variant)]
pub(super) enum InitialInput {
    Ready {
        /// What inspection accepted.
        input: Vec<TurnInput>,
        /// Mail that inspection refused keeps its wake lease until the caller drops this.
        submitted: Vec<TurnInput>,
    },
    Finished(TurnTaskResult),
}

pub(super) async fn admit_initial_input(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    input: Vec<TurnInput>,
) -> CodexResult<InitialInput> {
    if run_pending_session_start_hooks(sess, turn_context).await {
        return Ok(InitialInput::Finished(finish_stopped_session_start(sess, turn_context, input).await));
    }
    let state = sess.input_queue
        .turn_state_for_sub_id(&sess.active_turn, &turn_context.sub_id)
        .await;
    let inspected = inspect_inputs(sess, turn_context, &input, state.as_deref()).await?;
    if let Some(state) = state {
        let replay = super::super::InFlightTurnInput::inspected(&inspected.items, &inspected.prompt_context);
        let mut state = state.lock().await;
        if !input.is_empty() || !state.input_in_flight.is_empty() {
            state.input_in_flight = replay;
        }
    }
    let submitted = input;
    let input = inspected.items;
    if inspected.outcome.should_stop {
        record_inspected_inputs(sess, turn_context, &input).await?;
        return Ok(InitialInput::Finished(TurnTaskResult::default()));
    }
    if turn_context.extension_data.remove::<OpenedRemoteProject>().is_some() {
        return finish_opened_remote_project(sess, turn_context, &input).await.map(InitialInput::Finished);
    }
    Ok(InitialInput::Ready { input, submitted })
}
