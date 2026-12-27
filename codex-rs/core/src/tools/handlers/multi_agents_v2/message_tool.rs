//! Shared argument parsing and dispatch for the v2 agent messaging tools.
//!
//! `send_message` queues information; `followup_task` can wake one exact durable attempt.

mod ancestor_policy;
mod batch_outcome;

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
use codex_agent_task_store::AssignmentId;
use codex_agent_task_store::AttemptId;
use codex_protocol::error::CodexErr;
use codex_protocol::protocol::AgentProgressSnapshot;
use codex_protocol::tool_failure::ToolEffectsState;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_tools::ToolSpec;
use std::sync::Arc;
pub(crate) use ancestor_policy::ancestor_refusal;
use ancestor_policy::ancestor_message_refusal;
use batch_outcome::batch_message_output;

const ONE_RECIPIENT_FORM: &str =
    "Provide exactly one of `target` (or its alias `task_name`) or a non-empty `targets` list.";
const FOLLOWUP_ROOT_ONLY: &str = "Only the root may send a typed follow-up";
const FOLLOWUP_UNBOUND: &str =
    "no worker was woken; the requested IDs must match an active binding";
const FOLLOWUP_WITHOUT_ACTIVE_ATTEMPT: &str =
    "no worker was woken; the requested attempt is not active";
const FOLLOWUP_RECOVERY: &str = concat!(
    "Use details.current_task_recovery to read the current attempt, receipt and gates, and agent_team/list typed_tasks to check the receiver binding. ",
    "Do not silently retarget a successor. ",
    "For an eligible correction, use agent_control/amend and pass its returned attempt.attempt_id to followup_task; new work requires agent_control/spawn.",
);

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

fn conflicting_recipients(target: &str, task_name: &str) -> String {
    format!(
        "`target` ({target}) and `task_name` ({task_name}) name different recipients; supply one."
    )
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
    /// Accept task_name forwarded directly from agent_control/spawn.
    pub(crate) task_name: Option<String>,
    pub(crate) targets: Option<Vec<String>>,
    pub(crate) message: String,
    pub(crate) message_id: Option<String>,
    pub(crate) progress: Option<MessageProgress>,
}

// Only structured progress is replaceable. Never infer its revision from
// delivery order, or its owner from a recipient or a rebound agent path.
#[derive(Debug, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(crate) enum MessageProgress {
    Explicit(AgentProgressSnapshot),
    SenderAttempt { revision: u64 },
}

const PROGRESS_SENDER_UNBOUND: &str =
    "Only a bound worker can omit both progress identities. Otherwise supply task_id and attempt_id with revision.";

impl MessageProgress {
    fn resolve(self, invocation: &ToolInvocation) -> Result<AgentProgressSnapshot, FunctionCallError> {
        match self {
            Self::Explicit(snapshot) => Ok(snapshot),
            Self::SenderAttempt { revision } => {
                let turn = &invocation.step_context.turn;
                let session = &invocation.session;
                let binding = session.services.agent_control.task_coordinator()
                    .binding_for_turn(turn)
                    .filter(|binding| {
                        turn.session_source.is_non_root_agent()
                            && binding.thread_id.as_deref() == Some(session.thread_id.to_string().as_str())
                    })
                    .ok_or_else(|| message_refusal(ToolFailureCode::InvalidInput, PROGRESS_SENDER_UNBOUND))?;
                Ok(AgentProgressSnapshot {
                    task_id: binding.assignment_id.to_string(),
                    attempt_id: binding.attempt_id.to_string(),
                    revision,
                })
            }
        }
    }
}

// Both entrypoints accept the spawn result's task_name. Never guess between
// conflicting explicit recipients, even when an attempt also identifies one.
fn single_target(
    target: Option<String>,
    task_name: Option<String>,
) -> Result<Option<String>, FunctionCallError> {
    if let (Some(target), Some(task_name)) = (&target, &task_name)
        && target != task_name
    {
        return Err(FunctionCallError::RespondToModel(conflicting_recipients(target, task_name)));
    }
    Ok(target.or(task_name))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
/// Input for the MultiAgentV2 `followup_task` tool.
pub(crate) struct FollowupTaskArgs {
    #[serde(default, deserialize_with = "schema::present_string")]
    pub(crate) target: Option<String>,
    #[serde(default, deserialize_with = "schema::present_string")]
    pub(crate) task_name: Option<String>,
    pub(crate) assignment_id: AssignmentId,
    pub(crate) attempt_id: AttemptId,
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
        ToolName::plain("send_message")
    }

    fn spec(&self) -> ToolSpec {
        create_send_message_tool()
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
        let target = single_target(args.target, args.task_name)?;
        let progress = args.progress.map(|input| input.resolve(&invocation)).transpose()?;
        match (target, args.targets) {
            (Some(target), None) => handle_message_string_tool(
                invocation,
                MessageDeliveryMode::QueueOnly,
                target,
                message_content(args.message)?,
                args.message_id,
                progress,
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
                        let message_id = args.message_id.clone();
                        let progress = progress.clone();
                        async move {
                            let delivery = handle_message_string_tool(
                                recipient_invocation,
                                MessageDeliveryMode::QueueOnly,
                                target.clone(),
                                message,
                                message_id,
                                progress,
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
        let attempt = TypedFollowupAttempt {
            assignment_id: args.assignment_id,
            attempt_id: args.attempt_id,
        };
        let target = match single_target(args.target, args.task_name)? {
            Some(target) => target,
            // Pin a concrete ID, never a path that could resolve to a successor.
            // Canonical UUIDs cannot be mistaken for compact task-name aliases.
            None => invocation.session.services.agent_control.task_coordinator()
                .binding_for_assignment(attempt.assignment_id)
                .filter(|binding| attempt.matches(binding))
                .and_then(|binding| binding.thread_id)
                .and_then(|id| codex_protocol::ThreadId::from_string(&id).ok())
                .ok_or_else(|| followup_refusal(attempt, FOLLOWUP_UNBOUND))?
                .to_string(),
        };
        handle_message_string_tool(
            invocation,
            MessageDeliveryMode::Followup(attempt),
            target,
            message_content(args.message)?,
            /*message_id*/ None,
            /*progress*/ None,
            /*fanout_index*/ None,
        )
        .await
        .map(single_message_output)
        .map_err(|failure| failure.error)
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

fn single_message_output(value: JsonValue) -> Box<dyn ToolOutput> {
    boxed_tool_output(FunctionToolOutput::from_text(value.to_string(), Some(true)))
}

/// Handles the shared MultiAgentV2 message flow for both `send_message` and `followup_task`.
async fn handle_message_string_tool(
    invocation: ToolInvocation,
    mode: MessageDeliveryMode,
    target: String,
    message: String,
    message_id: Option<String>,
    progress: Option<AgentProgressSnapshot>,
    fanout_index: Option<usize>,
) -> Result<JsonValue, MessageDeliveryFailure> {
    if message_id.as_ref().is_some_and(|id| id.trim().is_empty() || id.len() > 256) {
        return Err(message_refusal(
            ToolFailureCode::InvalidInput,
            "message_id must be nonempty and at most 256 bytes",
        ).into());
    }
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
    use sha2::Digest;
    let retry_identity = message_id.as_deref()
        .map(|id| ("retry", "", id))
        .unwrap_or(("invocation", turn.sub_id.as_str(), call_id.as_str()));
    let identity = serde_json::to_vec(&(session.thread_id, receiver_thread_id,
        retry_identity)).map_err(|error|
        FunctionCallError::RespondToModel(format!("message identity serialization failed: {error}")))?;
    let identity = format!("{TOOL_MESSAGE_ID_PREFIX}{}", hex::encode(sha2::Sha256::digest(identity)));
    communication.id = Some(codex_protocol::ResponseItemId::from_server(identity.clone()));
    communication.progress = progress;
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
    let coverage_id = coverage.map(|mut coverage| std::mem::take(&mut coverage.id));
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

    let mut output = serde_json::json!({
        "message_id": message_id.unwrap_or(identity),
        "status": batch_outcome::RecipientStatus::Queued,
    });
    if let Some(coverage_id) = coverage_id {
        output["coverage_id"] = serde_json::Value::String(coverage_id);
    }
    Ok(output)
}
