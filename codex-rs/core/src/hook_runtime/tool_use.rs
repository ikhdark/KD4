use std::sync::Arc;

use codex_hooks::PermissionRequestDecision;
use codex_hooks::PermissionRequestOutcome;
use codex_hooks::PermissionRequestRequest;
use codex_hooks::PostToolUseOutcome;
use codex_hooks::PostToolUsePlan;
use codex_hooks::PostToolUseRequest;
use codex_hooks::PreToolUseOutcome;
use codex_hooks::PreToolUseRequest;
use codex_protocol::protocol::HookEventName;
use serde_json::Value;

use super::context::admit_hook_feedback;
use super::context::prepare_hook_feedback;
use super::emit_hook_completed_events;
use super::emit_hook_started_events;
use super::hook_permission_mode;
use super::record_additional_contexts;
use super::thread_spawn_subagent_hook_context;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::hook_names::HookToolName;
use crate::tools::sandboxing::PermissionRequestPayload;

pub(crate) enum PreToolUseHookResult {
    Continue { updated_input: Option<Value> },
    Blocked(String),
    ContextRecordingFailed(String),
}

/// Uses a native tool cwd for hook stdin, or leaves the turn cwd in effect.
fn hook_tool_cwd(
    tool_cwd: Option<codex_utils_path_uri::PathUri>,
) -> Option<codex_utils_absolute_path::AbsolutePathBuf> {
    tool_cwd?.to_abs_path().ok()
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

    let message = format!(
        "Tool call blocked by PreToolUse hook: {reason}. Tool: {}",
        tool_name.name()
    );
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
