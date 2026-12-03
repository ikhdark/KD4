use std::collections::HashSet;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use codex_analytics::CompactionTrigger;
use codex_analytics::HookRunFact;
use codex_analytics::build_track_events_context;
use codex_context_fragments::ModelContextBudget;
use codex_context_fragments::RenderedContextFragment;
use codex_hooks::ContextInjectingHookOutcome;
use codex_hooks::InterruptRequest;
use codex_hooks::PermissionRequestDecision;
use codex_hooks::PermissionRequestOutcome;
use codex_hooks::PermissionRequestRequest;
use codex_hooks::PostToolUseOutcome;
use codex_hooks::PostToolUsePlan;
use codex_hooks::PostToolUseRequest;
use codex_hooks::PreToolUseOutcome;
use codex_hooks::PreToolUseRequest;
use codex_hooks::StartHookTarget;
use codex_hooks::StopHookTarget;
use codex_hooks::StopOutcome;
use codex_hooks::SubagentHookContext;
use codex_hooks::UserPromptSubmitRequest;
use codex_otel::HOOK_RUN_DURATION_METRIC;
use codex_otel::HOOK_RUN_METRIC;
use codex_protocol::items::HookPromptFragment;
use codex_protocol::items::TurnItem;
use codex_protocol::items::UserMessageItem;
use codex_protocol::items::build_hook_prompt_message;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::HookCompletedEvent;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::HookRunStatus;
use codex_protocol::protocol::HookRunSummary;
use codex_protocol::protocol::HookStartedEvent;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::WarningEvent;
use codex_thread_store::ReadThreadParams;
use codex_utils_output_truncation::approx_token_count;
use serde_json::Value;
use tracing::instrument;

use crate::context::ContextualUserFragment;
use crate::context::HookAdditionalContext;
use crate::event_mapping::parse_turn_item;
use crate::session::TurnInput;
use crate::session::paired_lifecycle::StartHookInvocation;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::hook_names::HookToolName;
use crate::tools::sandboxing::PermissionRequestPayload;

/// Converts a tool-reported execution cwd into hook stdin `cwd`. Hooks run on
/// the host, so only a host-native absolute path can replace the host cwd;
/// anything else keeps the turn cwd, as before.
fn hook_tool_cwd(
    tool_cwd: Option<codex_utils_path_uri::PathUri>,
) -> Option<codex_utils_absolute_path::AbsolutePathBuf> {
    let tool_cwd = tool_cwd?;
    if tool_cwd.infer_path_convention() != Some(codex_utils_path_uri::PathConvention::native()) {
        return None;
    }
    tool_cwd.to_abs_path().ok()
}

#[derive(Default)]
pub(crate) struct HookRuntimeOutcome {
    pub should_stop: bool,
    pub stop_reason: Option<String>,
    pub additional_contexts: Vec<String>,
}

pub(crate) enum PreToolUseHookResult {
    Continue { updated_input: Option<Value> },
    Blocked(String),
    ContextRecordingFailed(String),
}

#[derive(Debug, Default)]
pub(crate) struct LegacyAfterAgentHookOutcome {
    pub(crate) aborted: bool,
}

pub(crate) struct TurnStopHookOutcome {
    pub(crate) stop: StopOutcome,
}

#[instrument(level = "trace", skip_all)]
pub(crate) async fn run_pending_session_start_hooks(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
) -> bool {
    while let Some(session_start_source) = sess.take_pending_session_start_source().await {
        // Pending session-start hooks are reused to dispatch thread-spawn subagent
        // starts. Other subagent sessions are internal/system work and do not run
        // start hooks.
        let target = match &turn_context.session_source {
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn { agent_role, .. })
                if matches!(
                    session_start_source,
                    codex_hooks::SessionStartSource::Startup
                ) =>
            {
                let context = subagent_hook_context(sess, agent_role);
                StartHookTarget::SubagentStart {
                    turn_id: turn_context.sub_id.clone(),
                    agent_id: context.agent_id,
                    agent_type: context.agent_type,
                }
            }
            SessionSource::SubAgent(_) => return false,
            _ => StartHookTarget::SessionStart {
                source: session_start_source,
            },
        };
        let request = codex_hooks::SessionStartRequest {
            session_id: sess.session_id().into(),
            cwd: turn_context.cwd().clone(),
            transcript_path: sess.hook_transcript_path().await,
            model: turn_context.model_info.slug.clone(),
            permission_mode: hook_permission_mode(turn_context),
            target,
        };
        let hooks = sess.hooks();
        let preview_runs =
            hooks.preview_session_start(&request, Some(turn_context.sub_id.as_str()));
        if run_context_injecting_hook(
            sess,
            turn_context,
            preview_runs,
            Some(turn_context.paired_lifecycle().start_hook_invocation()),
            hooks.run_session_start(request, Some(turn_context.sub_id.clone())),
        )
        .await
        .record_session_start_contexts(sess, turn_context)
        .await
        {
            return true;
        }
    }

    false
}

/// Runs matching `PreToolUse` hooks before a tool executes.
///
/// `tool_name` is the canonical name serialized to hook stdin. Matcher aliases
/// are internal compatibility names used only for selecting configured hook
/// handlers.
pub(crate) async fn run_pre_tool_use_hooks(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    tool_use_id: String,
    tool_name: &HookToolName,
    tool_input: &Value,
    tool_cwd: Option<codex_utils_path_uri::PathUri>,
) -> PreToolUseHookResult {
    let hooks = sess.hooks();
    if !hooks.has_handler_for(HookEventName::PreToolUse) {
        return PreToolUseHookResult::Continue {
            updated_input: None,
        };
    }
    let request = PreToolUseRequest {
        session_id: sess.session_id().into(),
        turn_id: turn_context.sub_id.clone(),
        subagent: thread_spawn_subagent_hook_context(sess, turn_context),
        cwd: turn_context.cwd().clone(),
        tool_cwd: hook_tool_cwd(tool_cwd),
        transcript_path: sess.hook_transcript_path().await,
        model: turn_context.model_info.slug.clone(),
        permission_mode: hook_permission_mode(turn_context),
        tool_name: tool_name.name().to_string(),
        matcher_aliases: tool_name.matcher_aliases().to_vec(),
        mcp_server_name: tool_name.mcp_server_name(),
        mcp_tool_name: tool_name.mcp_tool_name(),
        tool_use_id,
        tool_input: tool_input.clone(),
        turn_tool_calls: Vec::new(),
    };
    let history_count = turn_context.dispatched_tool_count();
    let preview_runs = hooks.preview_pre_tool_use(&request);
    emit_hook_started_events(sess, turn_context, preview_runs).await;

    let PreToolUseOutcome {
        hook_events,
        should_block,
        block_reason,
        additional_contexts,
        updated_input,
    } = hooks
        .run_pre_tool_use_with_tool_history(request, || {
            turn_context.dispatched_tool_names(history_count)
        })
        .await;
    emit_hook_completed_events(sess, turn_context, hook_events).await;
    // Reserve budget for the controlling denial before optional context.
    let block_reason = if should_block {
        prepare_hook_feedback(
            sess,
            turn_context,
            "pre_tool_use_denial",
            "tool",
            block_reason,
        )
        .await
    } else {
        None
    };
    let context_error = record_additional_contexts(sess, turn_context, additional_contexts)
        .await
        .err();
    if !should_block {
        return match context_error {
            Some(error) => PreToolUseHookResult::ContextRecordingFailed(format!(
                "Could not record hook context: {error}"
            )),
            None => PreToolUseHookResult::Continue { updated_input },
        };
    }

    let reason = block_reason
        .as_deref()
        .filter(|reason| !reason.trim().is_empty())
        .unwrap_or("no reason was provided by the hook");

    let message = if (tool_name.name() == "Bash" || tool_name.name() == "apply_patch")
        && let Some(command) = tool_input.get("command").and_then(Value::as_str)
    {
        format!("Command blocked by PreToolUse hook: {reason}. Command: {command}")
    } else {
        format!(
            "Tool call blocked by PreToolUse hook: {reason}. Tool: {}",
            tool_name.name()
        )
    };
    // An optional context failure must not mask the hook's policy decision.
    let message = match context_error {
        Some(error) => format!("{message}\nCould not record hook context: {error}"),
        None => message,
    };
    PreToolUseHookResult::Blocked(message)
}

// PermissionRequest hooks share the same preview/start/completed event flow as
// other hook types, but they return an optional decision instead of mutating
// tool input or post-run state.
pub(crate) async fn run_permission_request_hooks(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    run_id_suffix: &str,
    payload: PermissionRequestPayload,
    tool_cwd: Option<codex_utils_path_uri::PathUri>,
) -> Option<PermissionRequestDecision> {
    let hooks = sess.hooks();
    if !hooks.has_handler_for(HookEventName::PermissionRequest) {
        return None;
    }
    let request = PermissionRequestRequest {
        session_id: sess.session_id().into(),
        turn_id: turn_context.sub_id.clone(),
        subagent: thread_spawn_subagent_hook_context(sess, turn_context),
        cwd: turn_context.cwd().to_path_buf(),
        tool_cwd: hook_tool_cwd(tool_cwd),
        transcript_path: sess.hook_transcript_path().await,
        model: turn_context.model_info.slug.clone(),
        permission_mode: hook_permission_mode(turn_context),
        tool_name: payload.tool_name.name().to_string(),
        matcher_aliases: payload.tool_name.matcher_aliases().to_vec(),
        mcp_server_name: payload.tool_name.mcp_server_name(),
        mcp_tool_name: payload.tool_name.mcp_tool_name(),
        run_id_suffix: run_id_suffix.to_string(),
        tool_input: payload.tool_input,
    };
    let preview_runs = hooks.preview_permission_request(&request);
    emit_hook_started_events(sess, turn_context, preview_runs).await;

    let PermissionRequestOutcome {
        hook_events,
        decision,
    } = hooks.run_permission_request(request).await;
    emit_hook_completed_events(sess, turn_context, hook_events).await;

    match decision {
        Some(PermissionRequestDecision::Deny { message }) => {
            let message = admit_hook_feedback(
                sess, turn_context, "permission_request_denial", "tool", message,
            )
            .await;
            Some(PermissionRequestDecision::Deny { message })
        }
        decision => decision,
    }
}

/// Runs matching `PostToolUse` hooks after a tool has produced a successful output.
///
/// The `tool_name`, matcher aliases, `tool_input`, and `tool_response` values are
/// already adapted by the tool handler into the stable hook contract. Passing
/// raw internal tool data here would leak implementation details into user hook
/// matchers and hook logs.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_post_tool_use_hooks(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    plan: PostToolUsePlan,
    tool_use_id: String,
    tool_name: HookToolName,
    tool_input: Value,
    tool_response: Value,
    tool_cwd: Option<codex_utils_path_uri::PathUri>,
) -> PostToolUseOutcome {
    let request = PostToolUseRequest {
        session_id: sess.session_id().into(),
        turn_id: turn_context.sub_id.clone(),
        subagent: thread_spawn_subagent_hook_context(sess, turn_context),
        cwd: turn_context.cwd().clone(),
        tool_cwd: hook_tool_cwd(tool_cwd),
        transcript_path: sess.hook_transcript_path().await,
        model: turn_context.model_info.slug.clone(),
        permission_mode: hook_permission_mode(turn_context),
        tool_name: tool_name.name().to_string(),
        matcher_aliases: tool_name.matcher_aliases().to_vec(),
        mcp_server_name: tool_name.mcp_server_name(),
        mcp_tool_name: tool_name.mcp_tool_name(),
        tool_use_id,
        tool_input,
        tool_response,
    };
    let hooks = sess.hooks();
    let preview_runs = hooks.preview_planned_post_tool_use(&plan, &request);
    emit_hook_started_events(sess, turn_context, preview_runs).await;

    let mut outcome = hooks.run_planned_post_tool_use(plan, request).await;
    let feedback_role = if outcome.should_block { "developer" } else { "tool" };
    outcome.feedback_message = prepare_hook_feedback(
        sess, turn_context, "post_tool_use_feedback", feedback_role, outcome.feedback_message,
    )
    .await;
    if let Some(stop_reason) = &outcome.stop_reason {
        let _ = turn_context.post_tool_stop_reason.set(stop_reason.clone());
    }
    emit_hook_completed_events(sess, turn_context, std::mem::take(&mut outcome.hook_events)).await;
    outcome
}

#[instrument(level = "trace", skip_all)]
pub(crate) async fn run_turn_stop_hooks(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    hooks: &codex_hooks::Hooks,
    dispatched_mcp_servers: &HashSet<String>,
    stop_hook_active: bool,
    last_assistant_message: Option<String>,
) -> TurnStopHookOutcome {
    // Root turns run Stop; thread-spawned child turns run SubagentStop.
    let (target, transcript_path) = match &turn_context.session_source {
        SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            agent_role,
            parent_thread_id,
            ..
        }) => {
            let context = subagent_hook_context(sess, agent_role);
            let agent_transcript_path = sess.hook_transcript_path().await;
            let parent_transcript_path = match sess
                .services
                .thread_store
                .read_thread(ReadThreadParams {
                    thread_id: *parent_thread_id,
                    include_archived: true,
                    include_history: false,
                })
                .await
            {
                Ok(thread) => thread.rollout_path,
                Err(error) => {
                    tracing::warn!(
                        parent_thread_id = %parent_thread_id,
                        error = %error,
                        "failed to resolve parent transcript path for subagent hook"
                    );
                    None
                }
            };
            (
                StopHookTarget::SubagentStop {
                    agent_id: context.agent_id,
                    agent_type: context.agent_type,
                    agent_transcript_path,
                },
                parent_transcript_path,
            )
        }
        SessionSource::SubAgent(_) => {
            return TurnStopHookOutcome {
                stop: StopOutcome::default(),
            };
        }
        _ => (StopHookTarget::Stop, sess.hook_transcript_path().await),
    };
    let request = codex_hooks::StopRequest {
        session_id: sess.session_id().into(),
        turn_id: turn_context.sub_id.clone(),
        cwd: turn_context.cwd().clone(),
        transcript_path,
        model: turn_context.model_info.slug.clone(),
        permission_mode: hook_permission_mode(turn_context),
        stop_hook_active,
        last_assistant_message,
        target,
    };
    let preview_runs = hooks.preview_stop(&request, dispatched_mcp_servers);
    emit_hook_started_events(sess, turn_context, preview_runs).await;

    let mut outcome = hooks.run_stop(request, dispatched_mcp_servers).await;
    emit_hook_completed_events(sess, turn_context, std::mem::take(&mut outcome.hook_events)).await;
    match admit_stop_hook_fragments(
        sess,
        turn_context,
        std::mem::take(&mut outcome.continuation_fragments),
    )
    .await
    {
        Ok(fragments) => outcome.continuation_fragments = fragments,
        Err(()) => {
            // Keep the block, but do not resample with an incomplete set of directives
            // or tell the model to fetch a source that was not retained.
            outcome.block_reason = Some(
                "Required Stop hook feedback could not be retained; recovery is unavailable."
                    .to_string(),
            );
        }
    }
    TurnStopHookOutcome { stop: outcome }
}

#[instrument(level = "trace", skip_all)]
pub(crate) async fn run_turn_interrupt_hooks(sess: &Arc<Session>, turn_context: &Arc<TurnContext>) {
    // User-configured Interrupt hooks describe the root turn lifecycle. Internal
    // and thread-spawned subagent sessions have their own parent-owned terminal
    // lifecycle and must not dispatch a second Interrupt notification.
    if matches!(&turn_context.session_source, SessionSource::SubAgent(_)) {
        return;
    }

    let hooks = sess.hooks();
    let dispatched_mcp_servers = turn_context.dispatched_mcp_servers();
    let preview_runs = hooks.preview_interrupt(
        sess.session_id().into(),
        &turn_context.sub_id,
        &dispatched_mcp_servers,
    );
    if preview_runs.is_empty() {
        return;
    }

    let request = InterruptRequest {
        session_id: sess.session_id().into(),
        turn_id: turn_context.sub_id.clone(),
        cwd: turn_context.cwd().clone(),
        transcript_path: sess.hook_transcript_path().await,
        model: turn_context.model_info.slug.clone(),
        permission_mode: hook_permission_mode(turn_context),
    };

    // Interrupt hooks may inspect the transcript, so make the durable history
    // written by terminal preparation visible before the process starts.
    if let Err(error) = sess.flush_rollout().await {
        tracing::warn!(
            turn_id = %turn_context.sub_id,
            %error,
            "failed to flush rollout before Interrupt hooks"
        );
    }

    emit_hook_started_events(sess, turn_context, preview_runs).await;
    let outcome = hooks.run_interrupt(request, &dispatched_mcp_servers).await;
    emit_hook_completed_events(sess, turn_context, outcome.hook_events).await;
}

pub(crate) async fn run_pre_compact_hooks(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    trigger: CompactionTrigger,
) -> PreCompactHookOutcome {
    let request = codex_hooks::PreCompactRequest {
        session_id: sess.session_id().into(),
        turn_id: turn_context.sub_id.clone(),
        subagent: thread_spawn_subagent_hook_context(sess, turn_context),
        cwd: turn_context.cwd().clone(),
        transcript_path: sess.hook_transcript_path().await,
        model: turn_context.model_info.slug.clone(),
        trigger: compaction_trigger_label(trigger).to_string(),
    };
    let preview_runs = sess.hooks().preview_pre_compact(&request);
    emit_hook_started_events(sess, turn_context, preview_runs).await;

    let outcome = sess.hooks().run_pre_compact(request).await;
    emit_hook_completed_events(sess, turn_context, outcome.hook_events).await;
    if outcome.should_stop {
        PreCompactHookOutcome::Stopped {
            reason: outcome.stop_reason,
        }
    } else {
        PreCompactHookOutcome::Continue
    }
}

pub(crate) enum PreCompactHookOutcome {
    Continue,
    Stopped { reason: Option<String> },
}

pub(crate) enum PostCompactHookOutcome {
    Continue,
    Stopped { reason: Option<String> },
}

pub(crate) async fn run_pre_compact_hook_gate(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    trigger: CompactionTrigger,
) -> bool {
    match run_pre_compact_hooks(sess, turn_context, trigger).await {
        PreCompactHookOutcome::Continue => false,
        PreCompactHookOutcome::Stopped { reason } => {
            emit_hook_stop_reason(sess, turn_context, "PreCompact", reason.as_deref()).await;
            true
        }
    }
}

pub(crate) async fn run_post_compact_hooks(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    trigger: CompactionTrigger,
    compaction_summary: Option<&str>,
) -> PostCompactHookOutcome {
    let request = codex_hooks::PostCompactRequest {
        session_id: sess.session_id().into(),
        turn_id: turn_context.sub_id.clone(),
        subagent: thread_spawn_subagent_hook_context(sess, turn_context),
        cwd: turn_context.cwd().clone(),
        transcript_path: sess.hook_transcript_path().await,
        model: turn_context.model_info.slug.clone(),
        trigger: compaction_trigger_label(trigger).to_string(),
        compaction_summary: compaction_summary.map(str::to_owned),
    };
    let preview_runs = sess.hooks().preview_post_compact(&request);
    emit_hook_started_events(sess, turn_context, preview_runs).await;

    let outcome = sess.hooks().run_post_compact(request).await;
    emit_hook_completed_events(sess, turn_context, outcome.hook_events).await;
    if outcome.should_stop {
        PostCompactHookOutcome::Stopped {
            reason: outcome.stop_reason,
        }
    } else {
        PostCompactHookOutcome::Continue
    }
}

pub(crate) async fn run_post_compact_hook_gate(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    trigger: CompactionTrigger,
    compaction_summary: Option<&str>,
) -> bool {
    match run_post_compact_hooks(sess, turn_context, trigger, compaction_summary).await {
        PostCompactHookOutcome::Continue => false,
        PostCompactHookOutcome::Stopped { reason } => {
            emit_hook_stop_reason(sess, turn_context, "PostCompact", reason.as_deref()).await;
            true
        }
    }
}

#[instrument(level = "trace", skip_all)]
pub(crate) async fn run_legacy_after_agent_hook(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    input: &[ResponseItem],
    last_assistant_message: Option<String>,
) -> LegacyAfterAgentHookOutcome {
    let hooks = sess.hooks();
    if !hooks.has_legacy_after_agent_hooks() {
        return LegacyAfterAgentHookOutcome { aborted: false };
    }
    let mut abort_message = None;
    let input_messages = input
        .iter()
        .filter(|item| matches!(item, ResponseItem::Message { role, .. } if role == "user"))
        .filter_map(|item| match parse_turn_item(item) {
            Some(TurnItem::UserMessage(user_message)) => Some(user_message.message()),
            _ => None,
        })
        .collect();
    for hook_outcome in hooks
        .dispatch(codex_hooks::HookPayload {
            session_id: sess.session_id().into(),
            cwd: turn_context.cwd().clone(),
            client: turn_context.app_server_client_name.clone(),
            triggered_at: chrono::Utc::now(),
            hook_event: codex_hooks::HookEvent::AfterAgent {
                event: codex_hooks::HookEventAfterAgent {
                    thread_id: sess.thread_id,
                    turn_id: turn_context.sub_id.clone(),
                    input_messages,
                    last_assistant_message,
                },
            },
        })
        .await
    {
        let hook_name = hook_outcome.hook_name;
        let (error, should_abort) = match hook_outcome.result {
            codex_hooks::HookResult::Success => continue,
            codex_hooks::HookResult::FailedContinue(error) => (error, false),
            codex_hooks::HookResult::FailedAbort(error) => (error, true),
        };
        let action = if should_abort {
            "aborting operation"
        } else {
            "continuing"
        };
        tracing::warn!(
            turn_id = %turn_context.sub_id,
            hook_name = %hook_name,
            error = %error,
            "after_agent hook failed; {action}"
        );
        if !should_abort {
            sess.send_event(
                turn_context,
                EventMsg::Warning(WarningEvent {
                    message: format!(
                        "after_agent hook '{hook_name}' failed; continuing turn completion: {error}"
                    ),
                }),
            )
            .await;
        }
        if should_abort && abort_message.is_none() {
            abort_message = Some(format!(
                "after_agent hook '{hook_name}' failed and aborted turn completion: {error}"
            ));
        }
    }
    if let Some(message) = abort_message {
        let event = EventMsg::Error(codex_protocol::protocol::ErrorEvent {
            message,
            codex_error_info: Some(CodexErrorInfo::Other),
        });
        sess.send_event(turn_context, event).await;
        LegacyAfterAgentHookOutcome { aborted: true }
    } else {
        LegacyAfterAgentHookOutcome { aborted: false }
    }
}

pub(crate) async fn inspect_pending_input(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    pending_input_item: &TurnInput,
) -> HookRuntimeOutcome {
    match pending_input_item {
        TurnInput::UserInput { content, .. } => {
            let hooks = sess.hooks();
            if !hooks.has_handler_for(HookEventName::UserPromptSubmit) {
                return HookRuntimeOutcome::default();
            }
            let request = UserPromptSubmitRequest {
                session_id: sess.session_id().into(),
                turn_id: turn_context.sub_id.clone(),
                subagent: thread_spawn_subagent_hook_context(sess, turn_context),
                cwd: turn_context.cwd().clone(),
                transcript_path: sess.hook_transcript_path().await,
                model: turn_context.model_info.slug.clone(),
                permission_mode: hook_permission_mode(turn_context),
                prompt: UserMessageItem::new(content).message(),
            };
            let preview_runs = hooks.preview_user_prompt_submit(&request);
            run_context_injecting_hook(
                sess,
                turn_context,
                preview_runs,
                /*start_hook_invocation*/ None,
                hooks.run_user_prompt_submit(request),
            )
            .await
        }
        TurnInput::ResponseItem(_)
        | TurnInput::AdditionalContext { .. }
        | TurnInput::InternalResponseItem(_)
        | TurnInput::InterAgentCommunication(_) => HookRuntimeOutcome::default(),
    }
}

pub(crate) async fn record_pending_input(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    pending_input: TurnInput,
    additional_contexts: Vec<String>,
    steering: bool,
) -> std::io::Result<()> {
    match pending_input {
        TurnInput::AdditionalContext { values, .. } => {
            sess.record_additional_context_snapshot(turn_context, values)
                .await?;
        }
        TurnInput::UserInput { content, identity, .. } => {
            sess.record_user_prompt_and_emit_turn_item(turn_context, content.as_slice(), identity, steering)
                .await?;
        }
        TurnInput::ResponseItem(item) | TurnInput::InternalResponseItem(item) => {
            sess.record_conversation_items_ordered(turn_context, std::slice::from_ref(&item))
                .await?;
        }
        TurnInput::InterAgentCommunication(communication) => {
            sess.record_inter_agent_communication(turn_context, communication)
                .await?;
        }
    }
    record_additional_contexts(sess, turn_context, additional_contexts).await
}

async fn run_context_injecting_hook<Fut>(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    preview_runs: Vec<HookRunSummary>,
    start_hook_invocation: Option<StartHookInvocation>,
    outcome_future: Fut,
) -> HookRuntimeOutcome
where
    Fut: Future<Output = ContextInjectingHookOutcome>,
{
    if let Some(invocation) = start_hook_invocation {
        for run in preview_runs {
            sess.emit_scoped_start_hook_started(
                turn_context,
                invocation,
                HookStartedEvent {
                    turn_id: Some(turn_context.sub_id.clone()),
                    run,
                },
            )
            .await;
        }
    } else {
        emit_hook_started_events(sess, turn_context, preview_runs).await;
    }

    let ContextInjectingHookOutcome {
        hook_events,
        should_stop,
        stop_reason,
        additional_contexts,
    } = outcome_future.await;
    if let Some(invocation) = start_hook_invocation {
        for completed in hook_events {
            emit_hook_completed_metrics(turn_context, &completed);
            track_hook_completed_analytics(sess, turn_context, &completed);
            sess.emit_scoped_start_hook_completed(turn_context, invocation, completed)
                .await;
        }
    } else {
        emit_hook_completed_events(sess, turn_context, hook_events).await;
    }
    HookRuntimeOutcome {
        should_stop,
        stop_reason,
        additional_contexts,
    }
}

impl HookRuntimeOutcome {
    async fn record_session_start_contexts(
        self,
        sess: &Arc<Session>,
        turn_context: &Arc<TurnContext>,
    ) -> bool {
        if let Err(error) =
            record_session_start_additional_contexts(sess, turn_context, self.additional_contexts)
                .await
        {
            sess.send_event(
                turn_context,
                EventMsg::Error(codex_protocol::protocol::ErrorEvent {
                    message: format!("Could not record SessionStart hook context: {error}"),
                    codex_error_info: None,
                }),
            )
            .await;
            return true;
        }

        if self.should_stop {
            emit_hook_stop_reason(
                sess,
                turn_context,
                "SessionStart",
                self.stop_reason.as_deref(),
            )
            .await;
        }

        self.should_stop
    }
}

pub(crate) async fn emit_hook_stop_reason(
    sess: &Session,
    turn_context: &TurnContext,
    hook_name: &str,
    stop_reason: Option<&str>,
) {
    let stop_reason = stop_reason
        .filter(|reason| !reason.trim().is_empty())
        .unwrap_or("no reason was provided by the hook");
    sess.send_event(
        turn_context,
        EventMsg::Warning(WarningEvent {
            message: format!("{hook_name} hook stopped the operation: {stop_reason}"),
        }),
    )
    .await;
}

pub(crate) async fn record_additional_contexts(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    additional_contexts: Vec<String>,
) -> std::io::Result<()> {
    let developer_messages =
        prepare_additional_context_items(sess, turn_context, additional_contexts).await;
    if developer_messages.is_empty() {
        return Ok(());
    }

    sess.record_conversation_items_ordered(turn_context, developer_messages.as_slice())
        .await
}

async fn record_session_start_additional_contexts(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    additional_contexts: Vec<String>,
) -> std::io::Result<()> {
    // The startup hook aggregate is one source. Its latest contribution, not
    // every developer message ever delivered, is the effective value.
    let candidates = additional_contexts
        .into_iter()
        .enumerate()
        .map(|(index, text)| {
            let mut item = ContextualUserFragment::into(HookAdditionalContext::new(text));
            if let ResponseItem::Message { id, .. } = &mut item {
                *id = Some(codex_protocol::ResponseItemId::with_suffix(
                    "msg_startup_context",
                    index,
                ));
            }
            item
        })
        .collect();
    let candidates = sess.dedupe_existing_developer_contexts(candidates).await;
    let contexts = candidates
        .iter()
        .filter_map(single_developer_input_text)
        .map(str::to_owned)
        .collect();
    let mut developer_messages =
        prepare_additional_context_items(sess, turn_context, contexts).await;
    let mut sources = candidates.iter();
    for item in &mut developer_messages {
        // Whole-item admission can skip an oversized source and admit a later
        // one. Preserve attribution by matching its exact retained text, not
        // its position in the shortened list. Omission notices have no owner.
        let source = sources.find(|source| {
            single_developer_input_text(source) == single_developer_input_text(item)
        });
        if let (
            ResponseItem::Message { id, .. },
            Some(ResponseItem::Message { id: source_id, .. }),
        ) = (item, source)
        {
            *id = source_id.clone();
        }
    }
    if developer_messages.is_empty() {
        return Ok(());
    }
    sess.record_conversation_items_ordered(turn_context, developer_messages.as_slice())
        .await
}

pub(crate) fn dedupe_existing_developer_contexts(
    existing: &[ResponseItem],
    candidates: Vec<ResponseItem>,
) -> Vec<ResponseItem> {
    let mut retained = Vec::new();
    for candidate in candidates {
        // A single hook snapshot can repeat a body at multiple positions. Do
        // not charge that duplicate against the shared admission budget twice.
        if single_developer_input_text(&candidate).is_some_and(|text| {
            retained
                .iter()
                .any(|item| single_developer_input_text(item) == Some(text))
        }) {
            continue;
        }
        let source = match &candidate {
            ResponseItem::Message { id, .. } => id.as_ref(),
            _ => None,
        };
        let latest = existing
            .iter()
            .chain(retained.iter())
            .rev()
            .find(|item| {
                matches!(item, ResponseItem::Message { role, id, .. }
                if role == "developer" && source.is_none_or(|source| id.as_ref() == Some(source)))
            })
            .or_else(|| {
                // Older rollouts have no startup-source IDs and may group several
                // fragments into one developer message. Only the newest legacy
                // message is an effective fallback, never all historical bodies.
                existing.iter().rev().find(|item| {
                    matches!(item,
                ResponseItem::Message { role, id, .. }
                    if role == "developer" && id.as_ref().is_none_or(|id|
                        !id.as_str().starts_with("msg_startup_context_")))
                })
            });
        if single_developer_input_text(&candidate).is_none_or(|text| {
            !matches!(latest, Some(ResponseItem::Message { content, .. })
                if content.iter().any(|part| matches!(part,
                    codex_protocol::models::ContentItem::InputText { text: existing }
                        if existing == text)))
        }) {
            retained.push(candidate);
        }
    }
    retained
}

fn single_developer_input_text(item: &ResponseItem) -> Option<&str> {
    let ResponseItem::Message { role, content, .. } = item else {
        return None;
    };
    if role != "developer" {
        return None;
    }
    match content.as_slice() {
        [codex_protocol::models::ContentItem::InputText { text }] => Some(text),
        _ => None,
    }
}

pub(crate) fn post_tool_rejection_context_items(rejections: Vec<String>) -> Vec<ResponseItem> {
    // The hook-supplied reason was separately admitted. Keep the fixed control
    // message visible even when there is no budget left for optional context:
    // the tool already ran and its side effects were not undone.
    rejections
        .into_iter()
        .map(|text| ContextualUserFragment::into(HookAdditionalContext::new(text)))
        .collect()
}

pub(crate) async fn prepare_additional_context_items(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    additional_contexts: Vec<String>,
) -> Vec<ResponseItem> {
    if additional_contexts.is_empty() {
        return Vec::new();
    }
    let (mut messages, omitted_contexts) = {
        let mut budget = turn_context.hook_context_budget.lock().await;
        additional_context_messages_with_budget(additional_contexts, &mut budget)
    };
    if !omitted_contexts.is_empty() {
        let omitted = omitted_contexts.len();
        let (notice, _) = retain_omitted_hook_source(
            sess,
            turn_context,
            "hook_additional_context",
            omitted,
            omitted_contexts
                .into_iter()
                .map(|(index, text)| {
                    serde_json::json!({"role": "developer", "text": text, "source_index": index})
                })
                .collect(),
        )
        .await;
        messages.push(ContextualUserFragment::into(RenderedContextFragment::new(
            "developer", notice,
        )));
    }
    messages
}

// Keep the existing per-fragment limit in addition to the shared turn budget.
const HOOK_OUTPUT_TOKEN_LIMIT: usize = 2_500;
// Recovery controls are separate from optional hook bodies.
const HOOK_CONTEXT_CONTROL_BYTES: usize = 1024;

async fn retain_omitted_hook_source(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    source: &str,
    omitted: usize,
    items: Vec<Value>,
) -> (String, bool) {
    // Never hold the turn admission lock across artifact storage or event emission.
    let prefix = format!(
        "Omitted {omitted} whole hook fragment(s) due to the context budget; no partial instructions were admitted. "
    );
    let items = Value::Array(items);
    let recovery = match sess.retain_context_source_ref(source, &items).await {
        Ok(recovery) => Ok(recovery),
        Err(error) => {
            tracing::warn!(%error, source, "could not retain omitted hook context in session artifacts");
            // Do not retry the hook or lose the original when only the
            // session artifact store failed. The private spool is best effort
            // and short-lived, so use it only after durable retention fails.
            retain_hook_source_in_spool(sess, source, &items).await
        }
    };
    let (notice, recoverable) = match recovery {
        Ok(recovery) => {
            let notice = format!(
                "{prefix}Recover the exact source before acting on it; preserve its original role/authority. Recovery: {recovery}"
            );
            if notice.len() <= HOOK_CONTEXT_CONTROL_BYTES {
                (notice, true)
            } else {
                (format!("{prefix}Recovery locator exceeds the control limit; context remains unresolved."), false)
            }
        }
        Err(error) => {
            tracing::warn!(%error, source, "could not retain omitted hook context in the fallback spool");
            (format!("{prefix}Recovery unavailable; the missing context remains unresolved."), false)
        }
    };
    sess.send_event(
        turn_context,
        EventMsg::Warning(WarningEvent {
            message: if recoverable {
                format!("{source}: omitted {omitted} hook fragment(s) from inline context; complete source retained.")
            } else {
                format!("{source}: omitted {omitted} hook fragment(s); could not deliver a recovery locator.")
            },
        }),
    )
    .await;
    (notice, recoverable)
}

async fn retain_hook_source_in_spool(
    sess: &Arc<Session>,
    source: &str,
    items: &Value,
) -> anyhow::Result<Value> {
    let exact = serde_json::to_vec(&serde_json::json!({
        "kind": "context_source",
        "source": source,
        "items": items,
    }))?;
    let path = codex_hooks::retain_hook_completion_output(sess.thread_id(), &exact).await?;
    Ok(serde_json::json!({
        "recovery_tool": "read_file",
        "path": path.display().to_string(),
        "retention": "temporary; recover now",
    }))
}

async fn prepare_hook_feedback(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    source: &str,
    role: &str,
    text: Option<String>,
) -> Option<String> {
    Some(admit_hook_feedback(sess, turn_context, source, role, text?).await)
}

async fn admit_hook_feedback(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    source: &str,
    role: &str,
    text: String,
) -> String {
    if approx_token_count(&text) <= HOOK_OUTPUT_TOKEN_LIMIT
        && turn_context.hook_context_budget.lock().await.try_take(&text)
    {
        return text;
    }
    retain_omitted_hook_source(
        sess,
        turn_context,
        source,
        1,
        vec![serde_json::json!({"role": role, "text": text})],
    )
    .await
    .0
}

async fn admit_stop_hook_fragments(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    fragments: Vec<HookPromptFragment>,
) -> Result<Vec<HookPromptFragment>, ()> {
    let mut admitted = Vec::new();
    let mut omitted = Vec::new();
    let mut notice_anchor = None;
    {
        let mut budget = turn_context.hook_context_budget.lock().await;
        for (source_index, fragment) in fragments.into_iter().enumerate() {
            if fragment.text.trim().is_empty() {
                continue;
            }
            if approx_token_count(&fragment.text) <= HOOK_OUTPUT_TOKEN_LIMIT
                && let Some(ResponseItem::Message { content, .. }) =
                    build_hook_prompt_message(std::slice::from_ref(&fragment))
                && let [ContentItem::InputText { text }] = content.as_slice()
                && budget.try_take(text)
            {
                admitted.push(fragment);
            } else {
                notice_anchor.get_or_insert_with(|| (admitted.len(), fragment.hook_run_id.clone()));
                omitted.push((source_index, fragment));
            }
        }
    }
    if let Some((index, hook_run_id)) = notice_anchor {
        let (notice, recoverable) = retain_omitted_hook_source(
            sess,
            turn_context,
            "stop_hook_feedback",
            omitted.len(),
            omitted
                .into_iter()
                .map(|(index, fragment)| serde_json::json!({
                    "role": "user", "hook_run_id": fragment.hook_run_id, "text": fragment.text,
                    "source_index": index,
                }))
                .collect(),
        )
        .await;
        if !recoverable {
            return Err(());
        }
        // The notice occupies the first omitted position. The artifact carries
        // the original attribution for every omitted fragment.
        admitted.insert(index, HookPromptFragment::from_single_hook(notice, hook_run_id));
    }
    Ok(admitted)
}

fn additional_context_messages_with_budget(
    additional_contexts: Vec<String>,
    budget: &mut ModelContextBudget,
) -> (Vec<ResponseItem>, Vec<(usize, String)>) {
    let mut omitted = Vec::new();
    let messages = additional_contexts
        .into_iter()
        .enumerate()
        .filter_map(|(index, source)| {
            let within_fragment_budget = approx_token_count(&source) <= HOOK_OUTPUT_TOKEN_LIMIT;
            let text = HookAdditionalContext::new(source).render();
            if !within_fragment_budget || !budget.try_take(&text) {
                omitted.push((index, text));
                return None;
            }
            Some(ContextualUserFragment::into(RenderedContextFragment::new(
                "developer",
                text,
            )))
        })
        .collect::<Vec<_>>();
    (messages, omitted)
}

async fn emit_hook_started_events(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    preview_runs: Vec<HookRunSummary>,
) {
    for run in preview_runs {
        sess.send_event(
            turn_context,
            EventMsg::HookStarted(HookStartedEvent {
                turn_id: Some(turn_context.sub_id.clone()),
                run,
            }),
        )
        .await;
    }
}

pub(crate) async fn emit_hook_completed_events(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    completed_events: Vec<HookCompletedEvent>,
) {
    for completed in completed_events {
        emit_hook_completed_metrics(turn_context, &completed);
        track_hook_completed_analytics(sess, turn_context, &completed);
        sess.send_event(turn_context, EventMsg::HookCompleted(completed))
            .await;
    }
}

fn emit_hook_completed_metrics(turn_context: &TurnContext, completed: &HookCompletedEvent) {
    let tags = hook_run_metric_tags(&completed.run);
    turn_context
        .session_telemetry
        .counter(HOOK_RUN_METRIC, /*inc*/ 1, &tags);
    if let Some(duration_ms) = completed.run.duration_ms
        && let Ok(duration_ms) = u64::try_from(duration_ms)
    {
        turn_context.session_telemetry.record_duration(
            HOOK_RUN_DURATION_METRIC,
            Duration::from_millis(duration_ms),
            &tags,
        );
    }
}

fn track_hook_completed_analytics(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    completed: &HookCompletedEvent,
) {
    let (tracking, hook) =
        hook_run_analytics_payload(sess.thread_id.to_string(), turn_context, completed);
    sess.services
        .analytics_events_client
        .track_hook_run(tracking, hook);
}

fn hook_run_analytics_payload(
    thread_id: String,
    turn_context: &TurnContext,
    completed: &HookCompletedEvent,
) -> (codex_analytics::TrackEventsContext, HookRunFact) {
    (
        build_track_events_context(
            turn_context.model_info.slug.clone(),
            thread_id,
            completed
                .turn_id
                .clone()
                .unwrap_or_else(|| turn_context.sub_id.clone()),
            turn_context.originator.clone(),
        ),
        HookRunFact {
            event_name: completed.run.event_name,
            hook_source: completed.run.source,
            status: completed.run.status,
        },
    )
}

fn hook_run_metric_tags(run: &HookRunSummary) -> [(&'static str, &'static str); 3] {
    let hook_name = run.event_name.as_pascal_case_label();
    let hook_source = run.source.as_snake_case_label();
    let status = match run.status {
        HookRunStatus::Running => "running",
        HookRunStatus::Completed => "completed",
        HookRunStatus::Failed => "failed",
        HookRunStatus::Blocked => "blocked",
        HookRunStatus::Stopped => "stopped",
    };

    [
        ("hook_name", hook_name),
        ("source", hook_source),
        ("status", status),
    ]
}

fn hook_permission_mode(turn_context: &TurnContext) -> String {
    match turn_context.approval_policy.value() {
        AskForApproval::Never => "bypassPermissions",
        AskForApproval::UnlessTrusted | AskForApproval::OnRequest | AskForApproval::Granular(_) => {
            "default"
        }
    }
    .to_string()
}

fn thread_spawn_subagent_hook_context(
    sess: &Arc<Session>,
    turn_context: &TurnContext,
) -> Option<SubagentHookContext> {
    match &turn_context.session_source {
        SessionSource::SubAgent(SubAgentSource::ThreadSpawn { agent_role, .. }) => {
            Some(subagent_hook_context(sess, agent_role))
        }
        _ => None,
    }
}

fn subagent_hook_context(sess: &Arc<Session>, agent_role: &Option<String>) -> SubagentHookContext {
    SubagentHookContext {
        agent_id: sess.thread_id().to_string(),
        agent_type: agent_role
            .clone()
            .unwrap_or_else(|| crate::agent::role::DEFAULT_ROLE_NAME.to_string()),
    }
}

fn compaction_trigger_label(value: CompactionTrigger) -> &'static str {
    match value {
        CompactionTrigger::Manual => "manual",
        CompactionTrigger::Auto => "auto",
    }
}
