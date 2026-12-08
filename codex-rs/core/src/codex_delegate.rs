use std::collections::HashMap;
use std::sync::Arc;

use async_channel::Receiver;
use async_channel::Sender;
use codex_async_utils::OrCancelExt;
use codex_extension_api::LoadedUserInstructions;
use codex_protocol::approvals::ElicitationAction as ProtocolElicitationAction;
use codex_protocol::approvals::ElicitationRequestEvent;
use codex_protocol::protocol::ApplyPatchApprovalRequestEvent;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ExecApprovalRequestEvent;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::RequestUserInputEvent;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::Submission;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::request_permissions::PermissionGrantScope;
use codex_protocol::request_permissions::RequestPermissionsArgs;
use codex_protocol::request_permissions::RequestPermissionsEvent;
use codex_protocol::request_permissions::RequestPermissionsResponse;
use codex_protocol::request_user_input::RequestUserInputArgs;
use codex_protocol::request_user_input::RequestUserInputResponse;
use codex_protocol::user_input::UserInput;
use codex_utils_path_uri::PathUri;
use serde_json::Value;
use std::time::Duration;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::session::Codex;
use crate::session::CodexSpawnArgs;
use crate::session::CodexSpawnOk;
use crate::session::SUBMISSION_CHANNEL_CAPACITY;
use crate::session::emit_subagent_session_started;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use codex_login::AuthManager;
use codex_models_manager::manager::SharedModelsManager;
use codex_protocol::error::CodexErr;
use codex_protocol::protocol::InitialHistory;
use codex_protocol::protocol::MultiAgentVersion;

/// Start an interactive sub-Codex thread and return IO channels.
///
/// The returned `events_rx` yields non-approval events emitted by the sub-agent.
/// Approval requests are handled via `parent_session` and are not surfaced.
/// The returned `ops_tx` allows the caller to submit additional `Op`s to the sub-agent.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_codex_thread_interactive(
    config: Config,
    auth_manager: Arc<AuthManager>,
    models_manager: SharedModelsManager,
    parent_session: Arc<Session>,
    parent_ctx: Arc<TurnContext>,
    cancel_token: CancellationToken,
    subagent_source: SubAgentSource,
    initial_history: Option<InitialHistory>,
) -> Result<Codex, CodexErr> {
    let (tx_sub, rx_sub) = async_channel::bounded(SUBMISSION_CHANNEL_CAPACITY);
    let (tx_ops, rx_ops) = async_channel::bounded(SUBMISSION_CHANNEL_CAPACITY);
    let conversation_history = initial_history.unwrap_or(InitialHistory::New);
    let forked_from_thread_id = conversation_history.forked_from_id();
    let user_instructions = LoadedUserInstructions {
        instructions: parent_session.user_instructions().await,
        warnings: Vec::new(),
    };
    let CodexSpawnOk { codex, .. } = Box::pin(Codex::spawn(CodexSpawnArgs {
        config,
        allow_provider_model_fallback: false,
        user_instructions,
        installation_id: parent_session.installation_id.clone(),
        auth_manager,
        models_manager,
        environment_manager: parent_session
            .services
            .turn_environments
            .environment_manager(),
        skills_service: Arc::clone(&parent_session.services.skills_service),
        plugins_manager: Arc::clone(&parent_session.services.plugins_manager),
        mcp_manager: Arc::clone(&parent_session.services.mcp_manager),
        code_mode_session_provider: parent_session.services.code_mode_service.session_provider(),
        extensions: Arc::clone(&parent_session.services.extensions),
        conversation_history,
        requested_history_mode: None,
        session_source: SessionSource::SubAgent(subagent_source.clone()),
        forked_from_thread_id,
        parent_thread_id: Some(parent_session.thread_id),
        thread_source: Some(ThreadSource::Subagent),
        originator: parent_ctx.originator.clone(),
        agent_control: parent_session.services.agent_control.clone(),
        dynamic_tools: Vec::new(),
        metrics_service_name: None,
        user_shell_override: None,
        inherited_environments: Some(parent_ctx.environments.clone()),
        inherited_exec_policy: Some(Arc::clone(&parent_session.services.exec_policy)),
        parent_trace: None,
        environment_selections: parent_ctx.environments.to_selections(),
        thread_extension_init: codex_extension_api::ExtensionDataInit::default(),
        supports_openai_form_elicitation: parent_session
            .services
            .supports_openai_form_elicitation
            .load(std::sync::atomic::Ordering::Relaxed),
        analytics_events_client: Some(parent_session.services.analytics_events_client.clone()),
        thread_store: Arc::clone(&parent_session.services.thread_store),
        attestation_provider: parent_session.services.attestation_provider.clone(),
        inherited_multi_agent_version: Some(MultiAgentVersion::Disabled),
    }))
    .or_cancel(&cancel_token)
    .await??;
    let thread_config = codex.thread_config_snapshot().await;
    let client_metadata = parent_session.app_server_client_metadata().await;
    emit_subagent_session_started(
        &parent_session.services.analytics_events_client,
        client_metadata,
        codex.session.session_id(),
        codex.session.thread_id,
        Some(parent_session.thread_id),
        thread_config,
        subagent_source,
    );
    let codex = Arc::new(codex);

    // Keep both proxy directions on one liveness token. Parent cancellation still
    // cascades, while child termination or either forwarder failing tears down the
    // other direction as well.
    let delegate_liveness = cancel_token.child_token();
    let completed = CancellationToken::new();
    let completion_failed = CancellationToken::new();
    cancel_delegate_when_session_loop_terminates(
        &codex, delegate_liveness.clone(), completed.clone(), completion_failed.clone(),
    );
    let cancel_token_events = delegate_liveness.clone();
    let cancel_token_ops = delegate_liveness;

    // Forward events from the sub-agent to the consumer, filtering approvals and
    // routing them to the parent session for decisions.
    let parent_session_clone = Arc::clone(&parent_session);
    let parent_ctx_clone = Arc::clone(&parent_ctx);
    let codex_for_events = Arc::clone(&codex);

    tokio::spawn(async move {
        forward_events(
            codex_for_events,
            tx_sub,
            parent_session_clone,
            parent_ctx_clone,
            cancel_token_events,
            cancel_token,
            completed,
            completion_failed,
        )
        .await;
    });

    // Forward ops from the caller to the sub-agent.
    let codex_for_ops = Arc::clone(&codex);
    tokio::spawn(async move {
        forward_ops(codex_for_ops, rx_ops, cancel_token_ops).await;
    });

    Ok(Codex {
        tx_sub: tx_ops,
        rx_event: rx_sub,
        agent_status: codex.agent_status.clone(),
        session: Arc::clone(&codex.session),
        session_loop_termination: codex.session_loop_termination.clone(),
    })
}

fn cancel_delegate_when_session_loop_terminates(
    codex: &Codex,
    delegate_liveness: CancellationToken,
    completed: CancellationToken,
    completion_failed: CancellationToken,
) {
    let session_loop_termination = codex.session_loop_termination.clone();
    tokio::spawn(async move {
        if session_loop_termination.await.is_err() {
            completion_failed.cancel();
        }
        // A failed join also ends the producer. Deliver the events it accepted
        // before exit; native teardown runs after the bounded forwarding drain.
        completed.cancel();
        delegate_liveness.cancel();
    });
}

/// Convenience wrapper for one-time use with an initial prompt.
///
/// Internally calls the interactive variant, then immediately submits the provided input.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_codex_thread_one_shot(
    config: Config,
    auth_manager: Arc<AuthManager>,
    models_manager: SharedModelsManager,
    input: Vec<UserInput>,
    parent_session: Arc<Session>,
    parent_ctx: Arc<TurnContext>,
    cancel_token: CancellationToken,
    subagent_source: SubAgentSource,
    final_output_json_schema: Option<Value>,
    initial_history: Option<InitialHistory>,
) -> Result<Codex, CodexErr> {
    PreparedCodexOneShot::start(
        config,
        auth_manager,
        models_manager,
        parent_session,
        parent_ctx,
        cancel_token,
        subagent_source,
        initial_history,
    )
    .await?
    .submit_once(input, final_output_json_schema)
    .await
}

/// A one-shot child whose thread is initialized without submitting a model
/// request. Callers can finish deterministic preflight, then either submit once
/// or shut the child down without ever generating a turn.
pub(crate) struct PreparedCodexOneShot {
    io: Codex,
    child_cancel: CancellationToken,
}

impl PreparedCodexOneShot {
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn start(
        config: Config,
        auth_manager: Arc<AuthManager>,
        models_manager: SharedModelsManager,
        parent_session: Arc<Session>,
        parent_ctx: Arc<TurnContext>,
        cancel_token: CancellationToken,
        subagent_source: SubAgentSource,
        initial_history: Option<InitialHistory>,
    ) -> Result<Self, CodexErr> {
        let child_cancel = cancel_token.child_token();
        let io = Box::pin(run_codex_thread_interactive(
            config,
            auth_manager,
            models_manager,
            parent_session,
            parent_ctx,
            child_cancel.clone(),
            subagent_source,
            initial_history,
        ))
        .await?;
        Ok(Self {
            io,
            child_cancel,
        })
    }

    pub(crate) async fn submit_once(
        self,
        input: Vec<UserInput>,
        final_output_json_schema: Option<Value>,
    ) -> Result<Codex, CodexErr> {
        let turn_id = self.io.reserve_turn_id();
        let admitted = self
            .io
            .submit_with_start_admission(
                codex_protocol::protocol::Submission {
                    id: turn_id,
                    trace: None,
                    client_user_message_id: None,
                    op: Op::UserInput {
                        items: input,
                        final_output_json_schema,
                        allow_no_prose: false,
                        responsesapi_client_metadata: None,
                        additional_context: Default::default(),
                        thread_settings: Default::default(),
                    },
                },
                None,
                self.child_cancel.clone(),
            )
            .await;
        if let Err(error) = admitted {
            // Rejected input has no terminal. Close the unused event receiver so
            // required shutdown notifications cannot block cleanup.
            self.io.rx_event.close();
            let _ = self.io.shutdown_and_wait().await;
            return Err(error);
        }
        // Bridge events so we can observe completion and shut down automatically.
        let (tx_bridge, rx_bridge) = async_channel::bounded(SUBMISSION_CHANNEL_CAPACITY);
        let agent_status = self.io.agent_status.clone();
        let session = Arc::clone(&self.io.session);
        let session_loop_termination = self.io.session_loop_termination.clone();
        tokio::spawn(bridge_one_shot_events(
            self.io,
            tx_bridge,
            self.child_cancel,
        ));

        // For one-shot usage, return a closed `tx_sub` so callers cannot submit
        // additional ops after the initial request. Create a channel and drop the
        // receiver to close it immediately.
        let (tx_closed, rx_closed) = async_channel::bounded(SUBMISSION_CHANNEL_CAPACITY);
        drop(rx_closed);

        Ok(Codex {
            rx_event: rx_bridge,
            tx_sub: tx_closed,
            agent_status,
            session,
            session_loop_termination,
        })
    }
}

async fn bridge_one_shot_events(
    io: Codex,
    tx_bridge: Sender<Event>,
    child_cancel: CancellationToken,
) {
    while let Ok(Ok(event)) = io.next_event().or_cancel(&child_cancel).await {
        let should_shutdown = matches!(
            event.msg,
            EventMsg::TurnComplete(_) | EventMsg::TurnAborted(_)
        );
        if !matches!(
            codex_mcp::event_queue::send_event(&tx_bridge, event)
                .or_cancel(&child_cancel)
                .await,
            Ok(Ok(()))
        ) || should_shutdown
        {
            break;
        }
    }
    // The interactive event forwarder owns child shutdown. Signal it even if
    // the consumer closes or stops draining the one-shot output; queuing another
    // proxy operation first could itself block teardown. A healthy receiver has
    // already received the terminal event before this cancellation is signaled.
    child_cancel.cancel();
}

// Limit forwarded human interactions retained by one delegate. At capacity
// the child event queue supplies bounded backpressure rather than losing prompts.
const MAX_DELEGATE_INTERACTIONS: usize = 4;

async fn forward_events(
    codex: Arc<Codex>,
    tx_sub: Sender<Event>,
    parent_session: Arc<Session>,
    parent_ctx: Arc<TurnContext>,
    cancel_token: CancellationToken,
    parent_cancel: CancellationToken,
    completed: CancellationToken,
    completion_failed: CancellationToken,
) {
    let mut interactions = tokio::task::JoinSet::new();
    let cancelled = cancel_token.cancelled();
    tokio::pin!(cancelled);

    let producer_drained = loop {
        tokio::select! {
            biased;
            _ = parent_cancel.cancelled() => {
                shutdown_delegate(&codex).await;
                break false;
            }
            _ = completed.cancelled() => {
                drain_completed_events(&codex, &tx_sub, &parent_cancel, None).await;
                break true;
            }
            _ = &mut cancelled => {
                shutdown_delegate(&codex).await;
                break false;
            }
            joined = interactions.join_next(), if !interactions.is_empty() => {
                if let Some(Err(error)) = joined {
                    tracing::warn!(%error, "delegate interaction owner failed");
                    cancel_token.cancel();
                }
            }
            event = codex.next_event(), if interactions.len() < MAX_DELEGATE_INTERACTIONS => {
                let event = match event {
                    Ok(event) => event,
                    Err(_) => break false,
                };
                if is_delegate_interaction(&event.msg) {
                    interactions.spawn(forward_interaction(
                        Arc::clone(&codex),
                        Arc::clone(&parent_session),
                        Arc::clone(&parent_ctx),
                        cancel_token.clone(),
                        event,
                    ));
                } else if !is_filtered_child_event(&event.msg) {
                    match forward_event_or_shutdown(
                        &codex, &tx_sub, &cancel_token, &parent_cancel, &completed, event,
                    ).await {
                        EventForward::Sent => {}
                        EventForward::ProducerDrained => break true,
                        EventForward::Stopped => break false,
                    }
                }
            }
        }
    };
    cancel_token.cancel();
    if producer_drained && completion_failed.is_cancelled() {
        shutdown_delegate(&codex).await;
    }
    // Give already registered requests their usual cancellation path. The
    // parent Session's drop guards own cleanup if the bounded join expires.
    let _ = timeout(Duration::from_millis(500), async {
        while interactions.join_next().await.is_some() {}
    })
    .await;
}

fn is_delegate_interaction(msg: &EventMsg) -> bool {
    matches!(
        msg,
        EventMsg::ExecApprovalRequest(_)
            | EventMsg::ApplyPatchApprovalRequest(_)
            | EventMsg::RequestPermissions(_)
            | EventMsg::RequestUserInput(_)
            | EventMsg::ElicitationRequest(_)
    )
}

fn is_filtered_child_event(msg: &EventMsg) -> bool {
    matches!(
        msg,
        EventMsg::TokenCount(_)
            | EventMsg::SessionConfigured(_)
            | EventMsg::McpStartupUpdate(_)
            | EventMsg::McpStartupComplete(_)
    )
}

async fn forward_interaction(
    codex: Arc<Codex>,
    parent_session: Arc<Session>,
    parent_ctx: Arc<TurnContext>,
    cancel_token: CancellationToken,
    event: Event,
) {
    match event.msg {
        EventMsg::ExecApprovalRequest(request) => {
            handle_exec_approval(&codex, event.id, &parent_session, &parent_ctx, request, &cancel_token)
                .await;
        }
        EventMsg::ApplyPatchApprovalRequest(request) => {
            handle_patch_approval(&codex, &parent_session, &parent_ctx, request, &cancel_token).await;
        }
        EventMsg::RequestPermissions(request) => {
            handle_request_permissions(&codex, &parent_session, &parent_ctx, request, &cancel_token)
                .await;
        }
        EventMsg::RequestUserInput(request) => {
            handle_request_user_input(&codex, &parent_session, &parent_ctx, request, &cancel_token)
                .await;
        }
        EventMsg::ElicitationRequest(request) => {
            handle_elicitation_request(&codex, &parent_session, &parent_ctx, request, &cancel_token)
                .await;
        }
        _ => unreachable!("the delegate admits only interaction events here"),
    }
}

// Child call IDs are local to their origin; pending requests on the shared
// parent must never overwrite each other or consume a child's response ID.
fn delegate_parent_interaction_id() -> String {
    format!("delegate-{}", uuid::Uuid::new_v4())
}

/// Ask the delegate to stop and drain its events so background sends do not hit a closed channel.
async fn shutdown_delegate(codex: &Codex) {
    // Revoke admission and interrupt execution directly. Lifecycle commands are
    // best effort; a full mailbox must not prevent cancellation of the child.
    codex
        .session
        .shutting_down
        .store(true, std::sync::atomic::Ordering::Release);
    let session = Arc::clone(&codex.session);
    // Teardown has a session owner and must survive the bounded proxy drain.
    let mut shutdown = codex.session.terminal_tasks.spawn(async move {
        session.begin_shutdown().await;
        session.interrupt_task().await;
    });
    for op in [Op::Interrupt, Op::Shutdown] {
        let _ = codex.tx_sub.try_send(crate::session::QueuedSubmission {
            submission: Submission {
                id: uuid::Uuid::new_v4().to_string(),
                op,
                client_user_message_id: None,
                trace: None,
            },
            mailbox_admission: None,
            terminal_cleanup: None,
            manual_compact: None,
            preparation_permit: None,
        });
    }
    codex.tx_sub.close();
    let _ = timeout(Duration::from_millis(500), async {
        loop {
            tokio::select! {
                _ = &mut shutdown => break,
                event = codex.next_event() => {
                    if event.is_err() {
                        let _ = shutdown.await;
                        break;
                    }
                }
            }
        }
    })
    .await;
}

enum EventForward {
    Sent,
    ProducerDrained,
    Stopped,
}

async fn forward_event_or_shutdown(
    codex: &Codex,
    tx_sub: &Sender<Event>,
    cancel_token: &CancellationToken,
    parent_cancel: &CancellationToken,
    completed: &CancellationToken,
    event: Event,
) -> EventForward {
    let send = codex_mcp::event_queue::send_event(tx_sub, event.clone());
    tokio::pin!(send);
    tokio::select! {
        biased;
        _ = parent_cancel.cancelled() => {}
        result = &mut send => {
            if result.is_ok() {
                return EventForward::Sent;
            }
        }
        _ = completed.cancelled() => {
            drop(send);
            drain_completed_events(codex, tx_sub, parent_cancel, Some(event)).await;
            return EventForward::ProducerDrained;
        }
        _ = cancel_token.cancelled() => {}
    }
    cancel_token.cancel();
    shutdown_delegate(codex).await;
    EventForward::Stopped
}

async fn drain_completed_events(
    codex: &Codex,
    tx_sub: &Sender<Event>,
    parent_cancel: &CancellationToken,
    pending: Option<Event>,
) {
    let drain = async {
        // Child-loop completion has already stopped normal production. Do not
        // wait on a still-live Sender held by the proxy or on old human input.
        let queued = codex.rx_event.len();
        for event in pending.into_iter().chain((0..queued).map_while(|_| codex.rx_event.try_recv().ok())) {
            if is_filtered_child_event(&event.msg) || is_delegate_interaction(&event.msg) {
                continue;
            }
            if codex_mcp::event_queue::send_event(tx_sub, event).await.is_err() {
                return false;
            }
        }
        true
    };
    match timeout(Duration::from_millis(500), drain.or_cancel(parent_cancel)).await {
        Ok(Ok(true)) | Ok(Err(_)) => {}
        Ok(Ok(false)) => tracing::warn!("delegate terminal events undeliverable: receiver closed"),
        Err(_) => tracing::warn!("delegate terminal event drain exceeded its delivery deadline"),
    }
}

/// Forward ops from a caller to a sub-agent, respecting cancellation.
async fn forward_ops(
    codex: Arc<Codex>,
    rx_ops: Receiver<crate::session::QueuedSubmission>,
    cancel_token_ops: CancellationToken,
) {
    loop {
        let submission = match rx_ops.recv().or_cancel(&cancel_token_ops).await {
            Ok(Ok(submission)) => submission,
            Ok(Err(_)) | Err(_) => break,
        };
        // Preserve the original acknowledgement through the proxy. Creating a
        // second submission here would acknowledge forwarding instead of admission.
        if !matches!(
            codex
                .tx_sub
                .send(submission)
                .or_cancel(&cancel_token_ops)
                .await,
            Ok(Ok(()))
        ) {
            break;
        }
    }
    // Closing alone retains buffered submissions as long as a proxy sender
    // survives. Release their admission permits and acknowledgements as well.
    rx_ops.close();
    while let Ok(queued) = rx_ops.try_recv() {
        drop(queued);
    }
    cancel_token_ops.cancel();
}

/// Handle an ExecApprovalRequest by consulting the parent session and replying.
async fn handle_exec_approval(
    codex: &Codex,
    turn_id: String,
    parent_session: &Arc<Session>,
    parent_ctx: &Arc<TurnContext>,
    event: ExecApprovalRequestEvent,
    cancel_token: &CancellationToken,
) {
    let approval_id_for_op = event.effective_approval_id();
    let parent_approval_id = delegate_parent_interaction_id();
    let ExecApprovalRequestEvent {
        call_id,
        environment_id,
        command,
        cwd,
        cwd_uri,
        reason,
        network_approval_context,
        proposed_execpolicy_amendment,
        additional_permissions,
        available_decisions,
        ..
    } = event;
    let decision = await_approval_with_cancel(
        parent_session.request_command_approval(
            parent_ctx,
            call_id,
            Some(parent_approval_id.clone()),
            environment_id,
            command,
            cwd_uri.unwrap_or_else(|| PathUri::from_abs_path(&cwd)),
            reason,
            network_approval_context,
            proposed_execpolicy_amendment,
            additional_permissions,
            available_decisions,
        ),
        parent_session,
        &parent_approval_id,
        cancel_token,
    )
    .await;

    let _ = codex
        .submit(Op::ExecApproval {
            id: approval_id_for_op,
            turn_id: Some(turn_id),
            decision,
        })
        .or_cancel(cancel_token)
        .await;
}

/// Handle an ApplyPatchApprovalRequest by consulting the parent session and replying.
async fn handle_patch_approval(
    codex: &Codex,
    parent_session: &Arc<Session>,
    parent_ctx: &Arc<TurnContext>,
    event: ApplyPatchApprovalRequestEvent,
    cancel_token: &CancellationToken,
) {
    let ApplyPatchApprovalRequestEvent {
        call_id,
        changes,
        reason,
        grant_root,
        ..
    } = event;
    let parent_approval_id = delegate_parent_interaction_id();
    let decision = {
        let decision = parent_session.request_patch_approval(
            parent_ctx, parent_approval_id.clone(), changes, reason, grant_root,
        );
        await_approval_with_cancel(decision, parent_session, &parent_approval_id, cancel_token).await
    };
    let _ = codex
        .submit(Op::PatchApproval {
            id: call_id,
            decision,
        })
        .or_cancel(cancel_token)
        .await;
}

async fn handle_request_user_input(
    codex: &Codex,
    parent_session: &Arc<Session>,
    parent_ctx: &Arc<TurnContext>,
    event: RequestUserInputEvent,
    cancel_token: &CancellationToken,
) {
    let call_id = event.call_id;
    let id = event.turn_id;
    let parent_call_id = delegate_parent_interaction_id();
    let mut args = RequestUserInputArgs {
        questions: event.questions,
        auto_resolution_ms: None,
    };
    // A question emitted by a delegated runtime cannot authorize the parent
    // plan. Preserve ordinary forwarding and translate its wire IDs back only
    // for the child; the accepted parent input uses the non-authority IDs.
    let mut forwarded_scope_ids = Vec::new();
    for question in &mut args.questions {
        if question.id.starts_with(crate::plan_store::SCOPE_REDUCTION_QUESTION_PREFIX) {
            let delegated_id = format!("delegated_{}_{}", parent_call_id, question.id);
            let original = std::mem::replace(&mut question.id, delegated_id.clone());
            forwarded_scope_ids.push((delegated_id, original));
        }
    }
    let response_fut = async {
        parent_session
            .request_user_input_with_outcome(
                parent_ctx,
                parent_call_id.clone(),
                args,
                event.auto_resolution_ms,
            )
            .await
            .ok()
            .flatten()
    };
    let mut response = await_user_input_with_cancel(
        response_fut,
        parent_session,
        &parent_ctx.sub_id,
        &parent_call_id,
        cancel_token,
    )
    .await;
    for (forwarded, original) in forwarded_scope_ids {
        if let Some(answer) = response.answers.remove(&forwarded) {
            response.answers.insert(original, answer);
        }
    }
    let answer = codex.submit(Op::UserInputAnswer {
        id,
        call_id: Some(call_id),
        response,
    });
    tokio::pin!(answer);
    let accepted = tokio::select! {
        biased;
        result = &mut answer => result.is_ok(),
        () = cancel_token.cancelled() => {
            // Continue the same admission future; a new submission could
            // duplicate an answer already delivered to the child.
            matches!(timeout(Duration::from_millis(500), &mut answer).await, Ok(Ok(_)))
        }
    };
    if !accepted {
        cancel_token.cancel();
    }
}

fn protocol_elicitation_id(id: &codex_protocol::mcp::RequestId) -> rmcp::model::RequestId {
    match id {
        codex_protocol::mcp::RequestId::String(value) => {
            rmcp::model::NumberOrString::String(Arc::from(value.as_str()))
        }
        codex_protocol::mcp::RequestId::Integer(value) => {
            rmcp::model::NumberOrString::Number(*value)
        }
    }
}

async fn handle_elicitation_request(
    codex: &Codex,
    parent_session: &Arc<Session>,
    parent_ctx: &Arc<TurnContext>,
    event: ElicitationRequestEvent,
    cancel_token: &CancellationToken,
) {
    let rmcp_id = protocol_elicitation_id(&event.id);
    let request = parent_session.request_mcp_server_elicitation(
        parent_ctx,
        event.server_name.clone(),
        rmcp_id,
        event.request.clone(),
    );
    let response = tokio::select! {
        biased;
        _ = cancel_token.cancelled() => None,
        outcome = request => outcome.response,
    };
    let (decision, content, meta) = response.map_or(
        (ProtocolElicitationAction::Cancel, None, None),
        |response| {
            let decision = match response.action {
                codex_rmcp_client::ElicitationAction::Accept => ProtocolElicitationAction::Accept,
                codex_rmcp_client::ElicitationAction::Decline => ProtocolElicitationAction::Decline,
                codex_rmcp_client::ElicitationAction::Cancel => ProtocolElicitationAction::Cancel,
                // An action Codex cannot represent is not a user acceptance.
                _ => ProtocolElicitationAction::Cancel,
            };
            (decision, response.content, response.meta)
        },
    );
    let _ = codex
        .submit(Op::ResolveElicitation {
            server_name: event.server_name,
            request_id: event.id,
            decision,
            content,
            meta,
        })
        .or_cancel(cancel_token)
        .await;
}

async fn handle_request_permissions(
    codex: &Codex,
    parent_session: &Arc<Session>,
    parent_ctx: &Arc<TurnContext>,
    event: RequestPermissionsEvent,
    cancel_token: &CancellationToken,
) {
    let call_id = event.call_id;
    let parent_call_id = delegate_parent_interaction_id();
    let args = RequestPermissionsArgs {
        environment_id: event.environment_id,
        reason: event.reason,
        permissions: event.permissions,
    };
    let cwd = event.cwd.unwrap_or_else(|| parent_ctx.cwd().clone());
    let response_fut = parent_session.request_permissions_for_cwd(
        parent_ctx,
        parent_call_id.clone(),
        args,
        cwd,
        cancel_token.clone(),
    );
    let response =
        await_request_permissions_with_cancel(response_fut, parent_session, &parent_call_id, cancel_token)
            .await;
    let _ = codex
        .submit(Op::RequestPermissionsResponse {
            id: call_id,
            response,
        })
        .or_cancel(cancel_token)
        .await;
}

async fn await_user_input_with_cancel<F>(
    fut: F,
    parent_session: &Arc<Session>,
    sub_id: &str,
    call_id: &str,
    cancel_token: &CancellationToken,
) -> RequestUserInputResponse
where
    F: core::future::Future<Output = Option<RequestUserInputResponse>>,
{
    tokio::select! {
        biased;
        _ = cancel_token.cancelled() => {
            let empty = RequestUserInputResponse {
                disposition: Some(codex_protocol::request_user_input::RequestUserInputDisposition::Interrupted),
                answers: HashMap::new(),
                interrupted: true,
            };
            parent_session
                .notify_user_input_response_for_request(sub_id, Some(call_id), empty.clone())
                .await;
            empty
        }
        response = fut => response.unwrap_or_else(|| RequestUserInputResponse {
            disposition: Some(codex_protocol::request_user_input::RequestUserInputDisposition::Interrupted),
            answers: HashMap::new(),
            interrupted: true,
        }),
    }
}

async fn await_request_permissions_with_cancel<F>(
    fut: F,
    parent_session: &Session,
    call_id: &str,
    cancel_token: &CancellationToken,
) -> RequestPermissionsResponse
where
    F: core::future::Future<Output = Option<RequestPermissionsResponse>>,
{
    tokio::select! {
        biased;
        _ = cancel_token.cancelled() => {
            let empty = RequestPermissionsResponse {
                permissions: Default::default(),
                scope: PermissionGrantScope::Turn,
            };
            parent_session
                .notify_request_permissions_response(call_id, empty.clone())
                .await;
            empty
        }
        response = fut => response.unwrap_or_else(|| RequestPermissionsResponse {
            permissions: Default::default(),
            scope: PermissionGrantScope::Turn,
        }),
    }
}

/// Await an approval decision, aborting on cancellation.
async fn await_approval_with_cancel<F>(
    fut: F,
    parent_session: &Session,
    approval_id: &str,
    cancel_token: &CancellationToken,
) -> codex_protocol::protocol::ReviewDecision
where
    F: core::future::Future<Output = codex_protocol::protocol::ReviewDecision>,
{
    tokio::select! {
        biased;
        _ = cancel_token.cancelled() => {
            parent_session
                .notify_approval(approval_id, codex_protocol::protocol::ReviewDecision::Abort)
                .await;
            codex_protocol::protocol::ReviewDecision::Abort
        }
        decision = fut => {
            decision
        }
    }
}
