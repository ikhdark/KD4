//! Shared argument parsing and dispatch for the v2 agent messaging tools.
//!
//! `send_message` and `followup_task` share the same submission path and differ only in whether the
//! resulting `InterAgentCommunication` should wake the target immediately.

use super::*;
use crate::agent::task_coordinator::TypedFollowupAttempt;
use crate::agent_communication::AgentCommunicationContext;
use crate::agent_communication::AgentCommunicationKind;
use crate::tools::context::FunctionToolOutput;
use crate::tools::context::ToolCallSource;
use crate::tools::handlers::multi_agents_spec::create_followup_task_tool;
use crate::tools::handlers::multi_agents_spec::create_send_message_tool;
use codex_agent_task_store::AssignmentAdmissionOrigin;
use codex_agent_task_store::AttemptState;
use codex_protocol::error::CodexErr;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::tool_failure::ToolEffectsState;
use codex_protocol::tool_failure::ToolExecutionState;
use codex_protocol::tool_failure::ToolFailure;
use codex_protocol::tool_failure::ToolFailureCode;
use codex_tools::ToolSpec;
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MessageDeliveryMode {
    QueueOnly,
    TriggerTurn,
}

impl MessageDeliveryMode {
    /// Returns whether the produced communication should start a turn immediately.
    fn apply(self, communication: InterAgentCommunication) -> InterAgentCommunication {
        match self {
            Self::QueueOnly => InterAgentCommunication {
                trigger_turn: false,
                ..communication
            },
            Self::TriggerTurn => InterAgentCommunication {
                trigger_turn: true,
                ..communication
            },
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
/// Input for the MultiAgentV2 `send_message` tool.
pub(crate) struct SendMessageArgs {
    pub(crate) target: Option<String>,
    /// `spawn_agent` names this same value `task_name` in both its arguments
    /// and its result, so a caller forwarding that field is reading this API as
    /// written. Rejecting it failed the whole exec cell, including work the cell
    /// had already completed, over a spelling.
    pub(crate) task_name: Option<String>,
    pub(crate) targets: Option<Vec<String>>,
    pub(crate) message: String,
    pub(crate) message_id: Option<String>,
    pub(crate) progress: Option<codex_protocol::protocol::AgentProgressSnapshot>,
}

impl SendMessageArgs {
    /// The single recipient, under either accepted name.
    ///
    /// Supplying both is only an error when they disagree: the caller then has
    /// two different recipients in mind and the tool must not guess.
    fn single_target(&self) -> Result<Option<String>, FunctionCallError> {
        match (self.target.as_deref(), self.task_name.as_deref()) {
            (Some(target), Some(task_name)) if target != task_name => {
                Err(FunctionCallError::RespondToModel(format!(
                    "`target` ({target}) and `task_name` ({task_name}) name different recipients; supply one."
                )))
            }
            (Some(target), _) => Ok(Some(target.to_string())),
            (None, Some(task_name)) => Ok(Some(task_name.to_string())),
            (None, None) => Ok(None),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
/// Input for the MultiAgentV2 `followup_task` tool.
pub(crate) struct FollowupTaskArgs {
    pub(crate) target: String,
    pub(crate) message: String,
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
        let arguments = function_arguments(invocation.payload.clone())?;
        let args: SendMessageArgs = parse_arguments(&arguments).map_err(|error| {
            serde_json::from_str(&arguments)
                .ok()
                .and_then(|value| ancestor_refusal(&invocation.step_context.turn, &value))
                .map_or(error, ancestor_message_refusal)
        })?;
        let target = args.single_target()?;
        match (target, args.targets) {
            (Some(target), None) => handle_message_string_tool(
                invocation,
                MessageDeliveryMode::QueueOnly,
                target,
                args.message,
                args.message_id,
                args.progress,
                /*fanout_index*/ None,
            )
            .await
            .map(boxed_tool_output)
            .map_err(|failure| failure.error),
            (None, Some(targets)) if !targets.is_empty() => {
                let message = message_content(args.message)?;
                // Each recipient uses the same resolution, session boundary, and queue-only
                // delivery as the legacy call. A failure must not hide other outcomes.
                let outcomes = futures::future::join_all(targets.into_iter().enumerate().map(
                    |(index, target)| {
                        let recipient_invocation = invocation.clone();
                        let message = message.clone();
                        let message_id = args.message_id.clone();
                        let progress = args.progress.clone();
                        async move {
                            match handle_message_string_tool(
                                recipient_invocation,
                                MessageDeliveryMode::QueueOnly,
                                target.clone(),
                                message,
                                message_id,
                                progress,
                                Some(index),
                            )
                            .await
                            {
                                Ok(output) => serde_json::json!({"target": target, "status": "queued", "acknowledgment": serde_json::from_str::<serde_json::Value>(&output.into_text()).ok()}),
                                Err(failure) => serde_json::json!({
                                    "target": target, "status": "failed", "error": failure.error.to_string(),
                                    "admission": if failure.admission_uncertain { "uncertain" } else { "not_admitted" },
                                    "tool_failure": failure.error.failure(),
                                }),
                            }
                        }
                    },
                ))
                .await;
                let success = outcomes.iter().all(|outcome| outcome["status"] == "queued");
                let accepted = outcomes.iter().filter(|row| row["status"] == "queued")
                    .map(|row| row["target"].clone()).collect::<Vec<_>>();
                let failed = outcomes.iter().filter(|row| row["status"] == "failed")
                    .map(|row| row["target"].clone()).collect::<Vec<_>>();
                let uncertain = outcomes.iter().filter(|row| row["admission"] == "uncertain")
                    .map(|row| row["target"].clone()).collect::<Vec<_>>();
                let effects_unknown = outcomes.iter().any(|row| row["status"] == "failed"
                    && row["tool_failure"]["effects"] != "none");
                let mut value = serde_json::json!({
                    "status": if success { "success" } else if accepted.is_empty() { "failed" } else { "partial_success" },
                    "accepted_targets": accepted, "failed_targets": failed,
                    "uncertain_targets": uncertain, "recipients": outcomes,
                    "retry": "Do not resend accepted recipients. Recover uncertain admissions through their original owner; retry only otherwise authorized, confirmed no-effect refusals.",
                });
                if !success {
                    let mut failure = ToolFailure::new(ToolFailureCode::Failed,
                        "One or more recipients were not acknowledged; inspect per-recipient admissions.");
                    failure.execution_state = ToolExecutionState::Completed;
                    failure.effects = if effects_unknown {
                        ToolEffectsState::Unknown
                    } else if !accepted.is_empty() {
                        ToolEffectsState::Reported
                    } else {
                        ToolEffectsState::None
                    };
                    failure.details = Some(serde_json::json!({
                        "accepted_targets": accepted, "failed_targets": failed,
                        "uncertain_targets": uncertain, "per_recipient_outcomes": "/recipients",
                    }));
                    value["tool_failure"] = serde_json::json!(failure);
                }
                Ok(boxed_tool_output(codex_tools::JsonToolOutput::with_success(
                    value, Some(success),
                ).with_code_mode_failure_as_data()))
            }
            _ => Err(FunctionCallError::RespondToModel(
                "Provide exactly one of `target` (or its alias `task_name`) or a non-empty `targets` list."
                    .to_string(),
            )),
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
        let arguments = function_arguments(invocation.payload.clone())?;
        let args: FollowupTaskArgs = parse_arguments(&arguments).map_err(|error| {
            serde_json::from_str(&arguments)
                .ok()
                .and_then(|value| ancestor_refusal(&invocation.step_context.turn, &value))
                .map_or(error, ancestor_message_refusal)
        })?;
        handle_message_string_tool(
            invocation,
            MessageDeliveryMode::TriggerTurn,
            args.target,
            args.message,
            /*message_id*/ None,
            /*progress*/ None,
            /*fanout_index*/ None,
        )
        .await
        .map(boxed_tool_output)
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

pub(super) fn message_content(message: String) -> Result<String, FunctionCallError> {
    if message.trim().is_empty() {
        return Err(message_refusal(
            ToolFailureCode::InvalidInput,
            "Empty message can't be sent to an agent",
        ));
    }
    Ok(message)
}

/// Recipient-like keys of misaddressed sub-agent progress reports.
const RECIPIENT_KEYS: [&str; 8] = [
    "recipient", "to", "target", "targets", "task_name", "agent", "agent_path", "parent",
];

/// The ancestor policy, in place of the schema or lookup error, for a
/// sub-agent message whose every named recipient is an ancestor. Recorded
/// children retried `recipient`, then `target: "parent"`, before reaching the
/// policy at `/root` (audit 2026-10-28 #5).
pub(crate) fn ancestor_refusal(
    turn: &crate::session::turn_context::TurnContext,
    arguments: &serde_json::Value,
) -> Option<String> {
    let author = turn.session_source.get_agent_path().filter(|path| !path.is_root())?;
    let references = RECIPIENT_KEYS
        .iter()
        .filter_map(|key| arguments.get(key))
        .flat_map(|value| match value {
            serde_json::Value::Array(items) => items.iter().collect::<Vec<_>>(),
            value => vec![value],
        })
        .collect::<Vec<_>>();
    (!references.is_empty()
        && references.iter().all(|reference| {
            reference
                .as_str()
                .is_some_and(|reference| crate::agent::control::is_ancestor_reference(&author, reference))
        }))
    .then(|| crate::agent::control::ANCESTOR_PROGRESS_REFUSAL.to_string())
}

fn ancestor_message_refusal(message: String) -> FunctionCallError {
    message_refusal(ToolFailureCode::PermissionDenied, message)
}

fn message_refusal(code: ToolFailureCode, message: impl Into<String>) -> FunctionCallError {
    FunctionCallError::structured(ToolFailure::handler_refusal(code, message, "agent_message"))
}

// A routing/rehydration failure can leave runtime effects unknown without
// uncertainty about the caller's envelope: it never reached mailbox admission.
struct MessageDeliveryFailure {
    error: FunctionCallError,
    admission_uncertain: bool,
}

impl From<FunctionCallError> for MessageDeliveryFailure {
    fn from(error: FunctionCallError) -> Self {
        Self {
            error,
            admission_uncertain: false,
        }
    }
}

/// Handles the shared MultiAgentV2 message flow for both `send_message` and `followup_task`.
async fn handle_message_string_tool(
    invocation: ToolInvocation,
    mode: MessageDeliveryMode,
    target: String,
    message: String,
    message_id: Option<String>,
    progress: Option<codex_protocol::protocol::AgentProgressSnapshot>,
    fanout_index: Option<usize>,
) -> Result<FunctionToolOutput, MessageDeliveryFailure> {
    let message = message_content(message)?;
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
    let receiver_thread_id = match resolve_agent_target(&session, &turn, &target).await {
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
    let receiver_agent_path = receiver_agent.agent_path.clone().ok_or_else(|| {
        FunctionCallError::RespondToModel("target agent is missing an agent_path".to_string())
    })?;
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
        MessageDeliveryMode::TriggerTurn => AgentCommunicationKind::Followup,
    };
    let context = AgentCommunicationContext::new(kind, session.thread_id)
        .with_sender_turn(turn.sub_id.clone())
        .with_sender_validation_scope(turn.validation_root_turn.clone());
    let mut communication = mode.apply(communication);
    use sha2::Digest;
    let retry_identity = message_id.as_deref()
        .map(|id| ("retry", "", id))
        .unwrap_or(("invocation", turn.sub_id.as_str(), call_id.as_str()));
    let identity = serde_json::to_vec(&(session.thread_id, receiver_thread_id,
        retry_identity)).map_err(|error|
        FunctionCallError::RespondToModel(format!("message identity serialization failed: {error}")))?;
    let identity = format!("agent-message-{}", hex::encode(sha2::Sha256::digest(identity)));
    communication.id = Some(codex_protocol::ResponseItemId::from_server(identity.clone()));
    communication.progress = progress;
    let control = &session.services.agent_control;
    control
        .validate_inter_agent_communication(&communication, &context)
        .map_err(|err| ancestor_message_refusal(collab_agent_error(receiver_thread_id, err).to_string()))?;
    if mode == MessageDeliveryMode::TriggerTurn
        && receiver_agent
            .agent_path
            .as_ref()
            .is_some_and(AgentPath::is_root)
    {
        return Err(FunctionCallError::RespondToModel(
            "Follow-up tasks can't target the root agent".to_string(),
        ).into());
    }
    let mut typed_followup = None;
    if mode == MessageDeliveryMode::TriggerTurn {
        let coordinator = session.services.agent_control.task_coordinator();
        if let Some(binding) = coordinator
            .binding_for_agent_path(&receiver_agent_path)
            .filter(|binding| {
                binding.thread_id.as_deref() == Some(receiver_thread_id.to_string().as_str())
            })
        {
            // Check durable state before loading or waking the child. Turn preparation
            // still checks again: an active attempt can seal after this read.
            let authorization = tokio::select! {
                biased;
                _ = cancellation_token.cancelled() => {
                    return Err(FunctionCallError::RespondToModel(
                        "Follow-up task cancelled before delivery".to_string(),
                    ).into());
                }
                result = coordinator.get_agent_task_authorization(binding.assignment_id) => {
                    result.map_err(|error| FunctionCallError::RespondToModel(
                        task_store_error_detail("followup_task", error),
                    ))?
                }
            };
            if authorization.admission_origin == AssignmentAdmissionOrigin::Typed
                && (authorization.current_attempt.attempt_id != binding.attempt_id
                    || authorization.current_attempt.state != AttemptState::Active)
            {
                return Err(FunctionCallError::structured(
                    codex_protocol::tool_failure::ToolFailure::handler_refusal(
                        codex_protocol::tool_failure::ToolFailureCode::StaleInput,
                        format!(
                            "typed assignment {} has no active bound attempt; recover its current task and retained receipt with get_agent_task. For an eligible in-scope correction to a sealed worker assignment, use amend_agent_task before followup_task; otherwise explicitly admit authorized new work before requesting another turn",
                            binding.assignment_id
                        ),
                        "followup_task_attempt",
                    ),
                ).into());
            }
            if authorization.admission_origin == AssignmentAdmissionOrigin::Typed {
                typed_followup = Some(TypedFollowupAttempt {
                    assignment_id: binding.assignment_id,
                    attempt_id: binding.attempt_id,
                });
            }
        }
    }
    if cancellation_token.is_cancelled() {
        return Err(message_refusal(
            ToolFailureCode::Cancelled,
            "agent message cancelled before loading the receiver",
        ).into());
    }
    // Queue-only delivery has an existing retained owner even when the runtime
    // is cold. Reload only when there is no usable queue, or a turn is required.
    if mode == MessageDeliveryMode::TriggerTurn
        || !control.can_queue_inter_agent_communication(receiver_thread_id)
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
    let coverage_id = if mode == MessageDeliveryMode::TriggerTurn {
        let retained = if typed_followup.is_some() {
            session.retain_typed_followup_coverage(&turn, &call_id).await
        } else {
            session.retain_delegation_coverage(&turn, &call_id, /*standalone_batch*/ false, /*completed_batch*/ None).await
        };
        retained.map_err(|error| {
                FunctionCallError::RespondToModel(format!(
                    "followup_task: parent coverage could not be retained; no worker was woken: {error}"
                ))
            })?
    } else {
        None
    };

    if cancellation_token.is_cancelled() {
        let mut failure = ToolFailure::handler_refusal(
            ToolFailureCode::Cancelled,
            "agent message cancelled before mailbox admission",
            "agent_message",
        );
        if let Some(coverage_id) = coverage_id {
            failure.effects = ToolEffectsState::Reported;
            failure.details = Some(serde_json::json!({ "coverage_id": coverage_id }));
        }
        return Err(FunctionCallError::structured(failure).into());
    }

    if let (Some(attempt), Some(coverage_id)) = (typed_followup, coverage_id.as_deref()) {
        let coordinator = control.task_coordinator();
        let (Some(store), Some(root)) = (coordinator.store(), coordinator.root_session_id()) else {
            return Err(message_refusal(
                ToolFailureCode::RequiredOperationBlocked,
                "follow-up coverage owner is unavailable; no message was sent",
            ).into());
        };
        store.register_followup_coverage(codex_agent_task_store::FollowupCoverage {
            root_session_id: &root,
            sender_thread_id: &session.thread_id.to_string(),
            turn_id: &turn.sub_id,
            call_id: &call_id,
            coverage_id,
            receiver_thread_id: &receiver_thread_id.to_string(),
            assignment_id: attempt.assignment_id,
            attempt_id: attempt.attempt_id,
            message_id: &identity,
        }).await.map_err(|error| message_refusal(
            ToolFailureCode::RequiredOperationBlocked,
            format!("follow-up coverage was not bound; no message was sent: {error}"),
        ))?;
        // Do not cross the mailbox boundary on an observed cancellation,
        // including while joining the durable coverage registration.
        if cancellation_token.is_cancelled() {
            let mut failure = ToolFailure::handler_refusal(
                ToolFailureCode::Cancelled,
                "agent message cancelled after coverage registration but before mailbox admission",
                "agent_message",
            );
            failure.effects = ToolEffectsState::Reported;
            failure.details = Some(serde_json::json!({ "coverage_id": coverage_id }));
            return Err(FunctionCallError::structured(failure).into());
        }
    }

    // Once queued, settle acknowledgement and ownership even if the observer
    // is cancelled. The runtime commit barrier joins this exact handoff.
    let result = session
        .services
        .agent_control
        .send_inter_agent_communication_for_attempt(
            receiver_thread_id, communication, context, typed_followup,
        )
        .await
        .map_err(|err| {
            // The queue's InvalidRequest checks are all before envelope ownership.
            // An I/O/owner failure can instead occur after installation; keep it
            // uncertain and preserve the existing owner diagnostics.
            let queue_refused = mode == MessageDeliveryMode::QueueOnly
                && matches!(&err, CodexErr::InvalidRequest(_));
            let error = collab_agent_error(receiver_thread_id, err);
            if queue_refused {
                message_refusal(ToolFailureCode::InvalidInput, error.to_string()).into()
            } else {
                MessageDeliveryFailure {
                    error,
                    admission_uncertain: true,
                }
            }
        });
    result?;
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
        "accepted": true,
        "acknowledgment": "queue admission, including an already accepted identity or superseded progress revision; not consumption or task completion",
    });
    if let Some(coverage_id) = coverage_id {
        output["coverage_id"] = serde_json::Value::String(coverage_id);
    }
    Ok(FunctionToolOutput::from_text(output.to_string(), Some(true)))
}
