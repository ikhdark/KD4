//! Shared argument parsing and dispatch for the v2 agent messaging tools.
//!
//! `send_message` queues information; `followup_task` can wake one exact durable attempt.

mod ancestor_policy;
mod batch_outcome;
mod recipient_state;

use super::*;
use crate::agent::AgentControl;
use crate::agent::task_coordinator::TypedFollowupAttempt;
use crate::agent_communication::AgentCommunicationContext;
use crate::agent_communication::AgentCommunicationKind;
use crate::session::TOOL_MESSAGE_ID_PREFIX;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolCallSource;
use codex_tools::builtin_specs::create_followup_task_tool;
use codex_tools::builtin_specs::create_send_message_tool;
use codex_agent_task_store::AttemptAmendment;
use codex_agent_task_store::AttemptId;
use codex_agent_task_store::StoreError;
use codex_protocol::error::CodexErr;
use codex_protocol::tool_failure::ToolEffectsState;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_tools::ToolSpec;
use std::sync::Arc;
pub(crate) use ancestor_policy::ancestor_refusal;
use ancestor_policy::ancestor_message_refusal;
use batch_outcome::batch_message_output;
use recipient_state::EndedRecipient;

pub(crate) const SEND_MESSAGE_TOOL: &str = "send_message";
const ONE_RECIPIENT_FORM: &str =
    "Provide exactly one of `target` or a non-empty `targets` list.";
const IDLE_RECIPIENT: &str =
    "The recipient has no running turn. It reads this message only if the root starts another turn for it with followup_task.";
const FOLLOWUP_ROOT_ONLY: &str = "Only the root may send a typed follow-up";
const FOLLOWUP_TARGET_MISSING: &str = "followup_task: name the worker in target.";
const FOLLOWUP_UNBOUND: &str =
    "no worker was woken; the requested attempt is not the worker's current one";
const FOLLOWUP_WITHOUT_ACTIVE_ATTEMPT: &str =
    "no worker was woken; its attempt ended meanwhile";
const FOLLOWUP_RECOVERY: &str =
    "details.current_task_recovery reads the current attempt and its receipt. To reach the worker as it is now, name only target.";
/// The worker reads the request itself in the message, which the host cannot always read.
const CORRECTION_REASON: &str =
    "The root asks for a correction. Its message says what to change; the original assignment still applies.";

const CORRECTION_NOT_DELIVERED: &str =
    "The correction itself is open now, but your message never reached the worker, so nothing works on it. Once the cause is gone, call followup_task again with the same target and message. agent_control/abandon ends the assignment instead.";

/// The correction was opened before its message failed, and only the root can send that again.
fn undelivered_correction(failure: MessageDeliveryFailure) -> FunctionCallError {
    // An uncertain delivery says itself that it must not be repeated.
    if failure.admission == FailedAdmission::Uncertain {
        return failure.error;
    }
    let mut failure = failure.error.failure();
    failure.safe_next_actions.push(CORRECTION_NOT_DELIVERED.into());
    FunctionCallError::structured(failure)
}

/// Where a finished worker cannot take a correction, another one continues its work.
fn no_correction(target: &str, reason: &str) -> FunctionCallError {
    message_refusal(ToolFailureCode::InvalidInput, format!(
        "followup_task: {reason}. To continue this work use agent_control/spawn with takes_over:{}; it starts a worker with this one's record.",
        serde_json::json!(target),
    ))
}

fn followup_refusal(attempt: TypedFollowupAttempt, reason: &str) -> FunctionCallError {
    let mut failure = ToolFailure::handler_refusal(
        ToolFailureCode::StaleInput,
        format!(
            "followup_task: assignment_id={}, attempt_id={}: {reason}. {FOLLOWUP_RECOVERY}",
            attempt.assignment_id, attempt.attempt_id,
        ),
        "agent_message",
    );
    if let Some(details) = &mut failure.details {
        details["assignment_id"] = serde_json::json!(attempt.assignment_id);
        details["attempt_id"] = serde_json::json!(attempt.attempt_id);
        details["current_task_recovery"] = task::task_recovery(attempt.assignment_id, None);
    }
    FunctionCallError::structured(failure)
}

const CORRECTION_FOR_CURRENT_ATTEMPT: &str =
    "The task has a newer active attempt. If the message still fits it, pass details.current_call unchanged to followup_task.";
const LOOK_UP_ACTIVE_ATTEMPT: &str =
    "details.current_task_recovery shows which attempt is active now, if any. Without one, followup_task with target alone starts the correction.";

/// A correction for an ended attempt can be wrong for the next one, so the sender decides.
async fn refuse_ended_attempt(
    control: &AgentControl, attempt: TypedFollowupAttempt, text: Option<String>, failure: &mut ToolFailure, details: &mut serde_json::Value,
) {
    let Ok(task) = control.task_coordinator().get_agent_task_authorization(attempt.assignment_id).await else { return };
    let current = TypedFollowupAttempt { attempt_id: task.current_attempt.attempt_id, ..attempt };
    if attempt.is_active(&task.current_attempt) {
        return;
    }
    if current.is_active(&task.current_attempt) && let Some(text) = text {
        details["current_call"] = serde_json::json!({
            "assignment_id": current.assignment_id, "attempt_id": current.attempt_id, "message": text,
        });
        failure.safe_next_actions.push(CORRECTION_FOR_CURRENT_ATTEMPT.into());
    } else {
        details["current_task_recovery"] = task::task_recovery(attempt.assignment_id, None);
        failure.safe_next_actions.push(LOOK_UP_ACTIVE_ATTEMPT.into());
    }
}

const FOLLOWUP_ADMISSION_UNCONFIRMED: &str = concat!(
    "Mailbox admission was not confirmed. Use details.result_recovery for the exact attempt and any receipt. ",
    "A task snapshot does not prove this message was consumed; keep the original coverage_id open for the native follow-up owner. Do not send a new followup_task for this wake.",
);

fn unconfirmed_followup(
    error: FunctionCallError,
    attempt: TypedFollowupAttempt,
    message_id: &str,
    coverage_id: &str,
) -> FunctionCallError {
    let mut failure = error.failure();
    failure.details = Some(serde_json::json!({
        "assignment_id": attempt.assignment_id,
        "attempt_id": attempt.attempt_id,
        "message_id": message_id,
        "coverage_id": coverage_id,
        "result_recovery": task::task_recovery(attempt.assignment_id, Some(attempt.attempt_id)),
    }));
    failure.safe_next_actions.push(FOLLOWUP_ADMISSION_UNCONFIRMED.into());
    FunctionCallError::structured(failure)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MessageDeliveryMode {
    QueueOnly,
    Followup(TypedFollowupAttempt),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
/// Input for the MultiAgentV2 `send_message` tool.
pub(crate) struct SendMessageArgs {
    pub(crate) target: Option<String>,
    pub(crate) targets: Option<Vec<String>>,
    pub(crate) message: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
/// Input for the MultiAgentV2 `followup_task` tool.
pub(crate) struct FollowupTaskArgs {
    #[serde(default, deserialize_with = "schema::present_string")]
    pub(crate) target: Option<String>,
    /// Earlier versions also asked for both IDs.
    pub(crate) assignment_id: Option<String>,
    pub(crate) attempt_id: Option<AttemptId>,
    pub(crate) message: String,
}

// A misaddressed ancestor message gets the same policy refusal through
// either entrypoint, even if the arguments fail schema validation.
fn parse_message_args<T: for<'de> Deserialize<'de>>(
    invocation: &ToolInvocation,
) -> Result<T, FunctionCallError> {
    let arguments = function_arguments(invocation.payload.clone())?;
    parse_arguments(&arguments).map_err(|error| {
        serde_json::from_str(&arguments)
            .ok()
            .and_then(|value| ancestor_refusal(&invocation.step_context.turn, &value))
            .map_or(error, ancestor_message_refusal)
    })
}

pub(crate) struct SendMessageHandler;

impl ToolExecutor<ToolInvocation> for SendMessageHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain(SEND_MESSAGE_TOOL)
    }

    fn spec(&self) -> ToolSpec {
        create_send_message_tool()
    }

    fn supports_parallel_tool_calls(&self) -> bool {
        // A message touches no workspace file. Exclusive access would make it wait, in a cell,
        // for every command that runs beside it.
        true
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl SendMessageHandler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let args: SendMessageArgs = parse_message_args(&invocation)?;
        match (args.target, args.targets) {
            (Some(target), None) => handle_message_string_tool(
                invocation,
                MessageDeliveryMode::QueueOnly,
                target,
                message_content(args.message)?,
                /*fanout_index*/ None,
            )
            .await
            .map(single_message_output)
            .map_err(|failure| failure.error),
            (None, Some(targets)) if !targets.is_empty() => {
                let message = message_content(args.message)?;
                // Each recipient uses the same resolution, session boundary, and queue-only
                // delivery as a single-recipient call. A failure must not hide other outcomes.
                let deliveries = futures::future::join_all(targets.into_iter().enumerate().map(
                    |(index, target)| {
                        let recipient_invocation = invocation.clone();
                        let message = message.clone();
                        async move {
                            let delivery = handle_message_string_tool(
                                recipient_invocation,
                                MessageDeliveryMode::QueueOnly,
                                target.clone(),
                                message,
                                Some(index),
                            )
                            .await;
                            (target, delivery)
                        }
                    },
                ))
                .await;
                Ok(batch_message_output(deliveries))
            }
            _ => Err(FunctionCallError::RespondToModel(ONE_RECIPIENT_FORM.to_string())),
        }
    }
}

impl CoreToolRuntime for SendMessageHandler {
    // Same queue handoff as `followup_task`: a cancelled call settles its
    // admission before answering, so a resend cannot deliver it twice.
    fn waits_for_runtime_cancellation(&self) -> bool { true }
    fn cancellation_requires_commit_barrier(&self) -> bool { true }
    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::Function { .. })
    }
}

pub(crate) struct FollowupTaskHandler;

impl ToolExecutor<ToolInvocation> for FollowupTaskHandler {
    fn tool_name(&self) -> ToolName {
        ToolName::plain("followup_task")
    }

    fn spec(&self) -> ToolSpec {
        create_followup_task_tool()
    }

    fn handle(&self, invocation: ToolInvocation) -> codex_tools::ToolExecutorFuture<'_> {
        Box::pin(self.handle_call(invocation))
    }
}

impl FollowupTaskHandler {
    async fn handle_call(
        &self,
        invocation: ToolInvocation,
    ) -> Result<Box<dyn crate::tools::context::ToolOutput>, FunctionCallError> {
        let args: FollowupTaskArgs = parse_message_args(&invocation)?;
        if invocation.step_context.turn.session_source.is_non_root_agent() {
            return Err(message_refusal(ToolFailureCode::PermissionDenied, FOLLOWUP_ROOT_ONLY));
        }
        let message = message_content(args.message)?;
        let session = &invocation.session;
        let coordinator = session.services.agent_control.task_coordinator();
        let named = args.target.as_deref().or(args.assignment_id.as_deref())
            .ok_or_else(|| message_refusal(ToolFailureCode::InvalidInput, FOLLOWUP_TARGET_MISSING))?;
        let assignment_id = task::named_assignment(session, &invocation.step_context.turn, "followup_task", named)?;
        let task = coordinator.get_agent_task_authorization(assignment_id).await.map_err(|error| message_refusal(
            ToolFailureCode::RequiredOperationBlocked, task_store_error_detail("followup_task", error),
        ))?;
        let current = TypedFollowupAttempt { assignment_id, attempt_id: task.current_attempt.attempt_id };
        if let Some(requested) = args.attempt_id.filter(|requested| *requested != current.attempt_id) {
            return Err(followup_refusal(TypedFollowupAttempt { assignment_id, attempt_id: requested }, FOLLOWUP_UNBOUND));
        }
        let (attempt, correction) = if task.current_attempt.state.is_terminal() {
            (correction_attempt(coordinator, assignment_id, named).await?, true)
        } else {
            (current, false)
        };
        // Pin a concrete ID, never a path that could resolve to a successor.
        let failed = |failure: MessageDeliveryFailure| {
            if correction { undelivered_correction(failure) } else { failure.error }
        };
        let thread = coordinator.get_agent_task_binding(assignment_id).await.ok().flatten()
            .and_then(|binding| binding.thread_id)
            .ok_or_else(|| failed(followup_refusal(attempt, FOLLOWUP_UNBOUND).into()))?;
        handle_message_string_tool(
            invocation,
            MessageDeliveryMode::Followup(attempt),
            thread,
            message,
            /*fanout_index*/ None,
        )
        .await
        .map(|acknowledgment| single_message_output(Acknowledgment { correction, ..acknowledgment }))
        .map_err(failed)
    }
}

/// A follow-up to a finished worker asks for a correction. Starts the one that a write
/// assignment may have.
async fn correction_attempt(
    coordinator: &crate::agent::task_coordinator::AgentTaskCoordinator,
    assignment_id: codex_agent_task_store::AssignmentId,
    target: &str,
) -> Result<TypedFollowupAttempt, FunctionCallError> {
    let amendment = AttemptAmendment {
        source_manifest: None,
        reason: CORRECTION_REASON.to_string(),
        objective: None,
        acceptance_criteria: None,
        stop_condition: None,
    };
    match coordinator.amend_agent_task(assignment_id, amendment).await {
        Ok(attempt) => Ok(TypedFollowupAttempt { assignment_id, attempt_id: attempt.attempt_id }),
        // The store decides these before it writes anything.
        Err(error @ (StoreError::InvalidAssignment(_) | StoreError::AmendmentLimitReached(_)
            | StoreError::CorrectionNeedsWriteScope(_))) => Err(no_correction(target, &error.to_string())),
        Err(error) => Err(message_refusal(
            ToolFailureCode::RequiredOperationBlocked, task_store_error_detail("followup_task", error),
        )),
    }
}

impl CoreToolRuntime for FollowupTaskHandler {
    fn waits_for_runtime_cancellation(&self) -> bool { true }
    fn cancellation_requires_commit_barrier(&self) -> bool { true }
    fn matches_kind(&self, payload: &ToolPayload) -> bool {
        matches!(payload, ToolPayload::Function { .. })
    }
}

fn message_content(message: String) -> Result<String, FunctionCallError> {
    if message.trim().is_empty() {
        return Err(message_refusal(
            ToolFailureCode::InvalidInput,
            "Empty message can't be sent to an agent",
        ));
    }
    Ok(message)
}

fn message_refusal(code: ToolFailureCode, message: impl Into<String>) -> FunctionCallError {
    FunctionCallError::structured(ToolFailure::handler_refusal(code, message, "agent_message"))
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum FailedAdmission {
    NotAdmitted,
    Uncertain,
}

// A routing/rehydration failure can leave runtime effects unknown without
// uncertainty about the caller's envelope: it never reached mailbox admission.
struct MessageDeliveryFailure {
    error: FunctionCallError,
    admission: FailedAdmission,
}

impl From<FunctionCallError> for MessageDeliveryFailure {
    fn from(error: FunctionCallError) -> Self {
        Self {
            error,
            admission: FailedAdmission::NotAdmitted,
        }
    }
}

const ALREADY_QUEUED: &str =
    "You already sent this recipient the same text and it has not read it yet. It was not queued again.";

/// The messages of one turn by recipient and content, with their message IDs.
#[derive(Default)]
struct SentMessages(std::sync::Mutex<std::collections::HashMap<(codex_protocol::ThreadId, String), String>>);

/// What the sender of one queued message gets back.
#[derive(Serialize)]
struct Acknowledgment {
    message_id: String,
    status: batch_outcome::RecipientStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    coverage_id: Option<String>,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    ended: Option<EndedRecipient>,
    #[serde(skip_serializing_if = "Option::is_none")]
    delivery_note: Option<&'static str>,
    /// The worker had finished, so this started its one correction.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    correction: bool,
}

fn single_message_output(acknowledgment: Acknowledgment) -> Box<dyn ToolOutput> {
    let mut value = serde_json::json!(acknowledgment);
    if acknowledgment.ended.is_some() {
        value["ended_note"] = recipient_state::ATTEMPT_ENDED_NOTE.into();
    }
    boxed_tool_output(FunctionToolOutput::from_text(value.to_string(), Some(true)))
}

/// Handles the shared MultiAgentV2 message flow for both `send_message` and `followup_task`.
async fn handle_message_string_tool(
    invocation: ToolInvocation,
    mode: MessageDeliveryMode,
    target: String,
    message: String,
    fanout_index: Option<usize>,
) -> Result<Acknowledgment, MessageDeliveryFailure> {
    use sha2::Digest;
    let ToolInvocation {
        session,
        step_context,
        call_id,
        source,
        cancellation_token,
        ..
    } = invocation;
    let turn = Arc::clone(&step_context.turn);
    let receiver_thread_id = match super::target::resolve_message_target(&session, &turn, &target).await {
        Ok(thread_id) => thread_id,
        Err(error) => {
            return Err(ancestor_refusal(&turn, &serde_json::json!({ "target": target }))
                .map_or(error, ancestor_message_refusal).into());
        }
    };
    let receiver_agent = session
        .services
        .agent_control
        .ensure_agent_known(receiver_thread_id)
        .map_err(|err| collab_agent_error(receiver_thread_id, err))?;
    let receiver_agent_path = super::target::require_agent_path(receiver_agent.agent_path.clone())?;
    let author = turn
        .session_source
        .get_agent_path()
        .unwrap_or_else(AgentPath::root);
    // A direct call carries ciphertext, which cannot be addressed to another attempt here.
    let correction = (matches!(mode, MessageDeliveryMode::Followup(_)) && matches!(source, ToolCallSource::CodeMode { .. }))
        .then(|| message.clone());
    let content_hash = hex::encode(sha2::Sha256::digest(message.as_bytes()));
    let communication = match source {
        ToolCallSource::Direct => {
            communication_from_tool_message(author, receiver_agent_path.clone(), message)
        }
        // Nested JavaScript arguments do not pass through the provider's encrypted
        // parameter encoding. Sending them as ciphertext poisons the recipient's history.
        ToolCallSource::CodeMode { .. } => {
            communication_from_plaintext_message(author, receiver_agent_path.clone(), message)
        }
    };
    let kind = match mode {
        MessageDeliveryMode::QueueOnly => AgentCommunicationKind::Message,
        MessageDeliveryMode::Followup(_) => AgentCommunicationKind::Followup,
    };
    let context = AgentCommunicationContext::new(kind, session.thread_id)
        .with_sender_turn(turn.sub_id.clone())
        .with_sender_validation_scope(turn.validation_root_turn.clone());
    let mut communication = communication;
    communication.trigger_turn = matches!(mode, MessageDeliveryMode::Followup(_));
    let identity = serde_json::to_vec(&(session.thread_id, receiver_thread_id,
        &turn.sub_id, &call_id)).map_err(|error|
        FunctionCallError::RespondToModel(format!("message identity serialization failed: {error}")))?;
    let identity = format!("{TOOL_MESSAGE_ID_PREFIX}{}", hex::encode(sha2::Sha256::digest(identity)));
    communication.id = Some(codex_protocol::ResponseItemId::from_server(identity.clone()));
    let control = &session.services.agent_control;
    control
        .validate_inter_agent_communication(&communication, &context)
        .map_err(|err| ancestor_message_refusal(collab_agent_error(receiver_thread_id, err).to_string()))?;
    let typed_followup = if let MessageDeliveryMode::Followup(attempt) = mode {
        if receiver_agent_path.is_root() {
            return Err(message_refusal(
                ToolFailureCode::PermissionDenied,
                "Follow-up tasks can't target the root agent",
            ).into());
        }
        let coordinator = control.task_coordinator();
        let receiver_thread = receiver_thread_id.to_string();
        let is_bound = coordinator.binding_for_agent_path(&receiver_agent_path)
            .is_some_and(|binding| {
                binding.thread_id.as_deref() == Some(receiver_thread.as_str())
                    && attempt.matches(&binding)
            });
        if !is_bound {
            return Err(followup_refusal(attempt, FOLLOWUP_UNBOUND).into());
        }
        // Read durable state before waking or loading the child. Mailbox
        // admission and turn preparation both recheck this exact attempt.
        let authorization = tokio::select! {
            biased;
            _ = cancellation_token.cancelled() => {
                return Err(message_refusal(
                    ToolFailureCode::Cancelled, "Follow-up task cancelled before delivery",
                ).into());
            }
            result = coordinator.get_agent_task_authorization(attempt.assignment_id) => {
                result.map_err(|error| message_refusal(
                    ToolFailureCode::RequiredOperationBlocked,
                    task_store_error_detail("followup_task", error),
                ))?
            }
        };
        if !attempt.is_active(&authorization.current_attempt) {
            return Err(followup_refusal(attempt, FOLLOWUP_WITHOUT_ACTIVE_ATTEMPT).into());
        }
        Some(attempt)
    } else {
        None
    };
    let sent = turn.extension_data.get_or_init(SentMessages::default);
    let earlier = sent.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&(receiver_thread_id, content_hash.clone())).cloned();
    // Once it was read, the same words can answer another question.
    if mode == MessageDeliveryMode::QueueOnly
        && let Some(message_id) = earlier
        && let Some(queue) = control.retained_input_queue(receiver_thread_id)
        && queue.has_unread_message(&message_id).await
    {
        return Ok(Acknowledgment {
            message_id, status: batch_outcome::RecipientStatus::Queued, coverage_id: None, ended: None,
            delivery_note: Some(ALREADY_QUEUED), correction: false,
        });
    }
    if cancellation_token.is_cancelled() {
        return Err(message_refusal(
            ToolFailureCode::Cancelled,
            "agent message cancelled before loading the receiver",
        ).into());
    }
    // Queue-only delivery has an existing retained owner even when the runtime
    // is cold. Reload only when there is no usable queue, or a turn is required.
    if typed_followup.is_some() || !control.can_queue_inter_agent_communication(receiver_thread_id)
    {
        let resume_config = build_agent_resume_config(turn.as_ref())?;
        control
            .ensure_v2_agent_loaded(resume_config, receiver_thread_id)
            .await
            .map_err(|err| collab_agent_error(receiver_thread_id, err))?;
    }
    if cancellation_token.is_cancelled() {
        return Err(message_refusal(
            ToolFailureCode::Cancelled,
            "agent message cancelled before admission",
        ).into());
    }
    let mut coverage = if let Some(attempt) = typed_followup {
        Some(session.retain_typed_followup_coverage(
            &turn, &call_id, receiver_thread_id, attempt, identity.clone(),
        ).await.map_err(|error| FunctionCallError::structured(ToolFailure::new(
            ToolFailureCode::RequiredOperationBlocked,
            format!("followup_task: parent coverage could not be retained; no message was sent: {error}"),
        )))?)
    } else {
        None
    };

    let refusal = if cancellation_token.is_cancelled() {
        Some((ToolFailureCode::Cancelled, "agent message cancelled before mailbox admission".to_owned()))
    } else {
        // An aborted waiter after this point cannot establish non-admission.
        if let Some(coverage) = &mut coverage {
            coverage.begin_dispatch();
        }
        match control.send_inter_agent_communication_for_attempt(
            receiver_thread_id, communication, context, typed_followup,
        ).await {
            Ok(_) => None,
            Err(err) => {
                let invalid = matches!(&err, CodexErr::InvalidRequest(_));
                let not_admitted = AgentControl::send_error_precedes_delivery(&err);
                let error = collab_agent_error(receiver_thread_id, err);
                if invalid && mode == MessageDeliveryMode::QueueOnly {
                    return Err(message_refusal(ToolFailureCode::InvalidInput, error.to_string()).into());
                }
                if !not_admitted {
                    let error = match (typed_followup, coverage.as_ref()) {
                        (Some(attempt), Some(coverage)) =>
                            unconfirmed_followup(error, attempt, &identity, &coverage.id),
                        _ => error,
                    };
                    return Err(MessageDeliveryFailure { error, admission: FailedAdmission::Uncertain });
                }
                if coverage.is_none() {
                    // Routing failed before admission; retain any uncertainty about runtime effects.
                    return Err(error.into());
                }
                Some((ToolFailureCode::Failed, error.to_string()))
            }
        }
    };
    if let Some((code, message)) = refusal {
        let Some(coverage) = coverage else {
            return Err(message_refusal(code, message).into());
        };
        let mut failure = ToolFailure::new(code, message).with_completed_execution();
        let mut details = serde_json::json!({ "coverage_id": coverage.id });
        if let Some(attempt) = typed_followup {
            refuse_ended_attempt(control, attempt, correction, &mut failure, &mut details).await;
        }
        if coverage.is_fresh() {
            failure.dispatch_state = Some(codex_protocol::tool_failure::ToolDispatchState::NotAdmitted);
            match coverage.refused().await {
                Ok(()) => failure.effects = ToolEffectsState::Reported,
                Err(error) => details["coverage_settlement_error"] = error.to_string().into(),
            }
        }
        failure.details = Some(details);
        return Err(FunctionCallError::structured(failure).into());
    }
    if let Some(attempt) = typed_followup {
        control.task_coordinator().forget_halted(attempt.attempt_id);
        control.start_upkeep(&session, &turn);
    }
    if mode == MessageDeliveryMode::QueueOnly {
        sent.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert((receiver_thread_id, content_hash), identity.clone());
    }
    let coverage_id = coverage.map(|mut coverage| std::mem::take(&mut coverage.id));
    let receiver_is_root = receiver_agent_path.is_root();
    let ended = match mode {
        MessageDeliveryMode::QueueOnly => recipient_state::ended_recipient(
            control, &receiver_agent_path, receiver_thread_id,
        ).await,
        // A follow-up is only admitted for an active attempt, which it starts.
        MessageDeliveryMode::Followup(_) => None,
    };
    emit_sub_agent_activity(
        &session,
        &turn,
        SubAgentActivityItem {
            // Distinguish activity rows while using the shared call identity for
            // delivery, so aliases of one receiver cannot enqueue twice.
            id: fanout_index.map_or_else(|| call_id.clone(), |index| format!("{call_id}:{index}")),
            agent_thread_id: receiver_thread_id,
            agent_path: receiver_agent_path,
            kind: SubAgentActivityKind::Interacted,
        },
    )
    .await;

    // Look after the handoff: a turn that ended before it cannot read the message.
    // An idle root reads its mail in its next turn, which needs no follow-up.
    let is_idle = ended.is_none() && mode == MessageDeliveryMode::QueueOnly && !receiver_is_root
        && matches!(control.spawn_child_running(receiver_thread_id).await, Ok(false));
    Ok(Acknowledgment {
        message_id: identity,
        status: batch_outcome::RecipientStatus::Queued,
        coverage_id,
        ended,
        delivery_note: is_idle.then_some(IDLE_RECIPIENT),
        correction: false,
    })
}
