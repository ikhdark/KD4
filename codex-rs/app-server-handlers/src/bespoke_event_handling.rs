//! Translate core events in listener order. The match only picks the owner of an event;
//! each owner decides what that event changes and publishes.

mod approvals;
mod client_responses;
mod closed_agent_watch;
mod command_output;
mod elicitation;
mod hook_notices;
mod item_events;
mod mcp_startup;
mod model_notices;
mod permission_request;
mod rollback;
mod thread_settings;
mod turn_completion;
mod turn_error;
mod turn_events;
mod turn_start;
mod user_input;

pub(crate) use self::command_output::CommandOutputDecoder;
pub(crate) use self::elicitation::with_startup_mcp_elicitation;

use self::approvals::request_command_approval;
use self::approvals::request_file_change_approval;
use self::elicitation::request_elicitation;
use self::hook_notices::publish_hook_completed;
use self::hook_notices::publish_hook_started;
use self::item_events::publish_item_completed;
use self::item_events::publish_item_delta;
use self::item_events::publish_item_started;
use self::item_events::publish_item_update;
use self::mcp_startup::publish_mcp_startup_complete;
use self::mcp_startup::publish_mcp_startup_update;
use self::model_notices::publish_model_reroute;
use self::model_notices::publish_model_verification;
use self::model_notices::publish_moderation_metadata;
use self::model_notices::publish_safety_buffering;
use self::permission_request::request_permissions;
use self::rollback::answer_rollback;
use self::thread_settings::publish_applied_settings;
use self::turn_completion::settle_aborted_turn;
use self::turn_completion::settle_completed_turn;
use self::turn_error::report_error;
use self::turn_error::report_stream_error;
use self::turn_events::handle_token_count_event;
use self::turn_events::handle_turn_diff;
use self::turn_events::handle_turn_plan_update;
use self::turn_events::maybe_emit_raw_response_item_completed;
use self::turn_start::announce_turn_started;
use self::user_input::request_user_input;

use crate::outgoing_message::ThreadScopedOutgoingMessageSender;
use crate::thread_state::ThreadState;
use crate::thread_status::ThreadWatchManager;
use codex_app_server_protocol_types::DeprecationNoticeNotification;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::McpToolCallProgressNotification;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::WarningNotification;
use codex_core::CodexThread;
use codex_core::ThreadManager;
use codex_protocol::ThreadId;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use std::sync::Arc;

fn client_error_response(err: &impl std::fmt::Debug) -> String {
    format!("request failed with client error: {err:?}")
}

fn mcp_tool_call_progress_notification(
    conversation_id: ThreadId,
    turn_id: String,
    item_id: String,
    message: String,
    progress: Option<f64>,
    total: Option<f64>,
) -> ServerNotification {
    ServerNotification::McpToolCallProgress(McpToolCallProgressNotification {
        thread_id: conversation_id.to_string(),
        turn_id,
        item_id,
        message,
        progress,
        total,
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn apply_bespoke_event_handling(
    event: Event,
    conversation_id: ThreadId,
    conversation: Arc<CodexThread>,
    thread_manager: Arc<ThreadManager>,
    outgoing: ThreadScopedOutgoingMessageSender,
    thread_state: Arc<tokio::sync::Mutex<ThreadState>>,
    thread_watch_manager: ThreadWatchManager,
    thread_list_state_permit: Arc<crate::request_processors::ThreadListState>,
    queue_pause_error: Option<JSONRPCErrorError>,
    command_output: &mut CommandOutputDecoder,
) {
    let Event {
        id: event_turn_id,
        msg,
    } = event;
    match msg {
        EventMsg::TurnPhaseChanged(payload) => {
            let is_current = thread_state
                .lock()
                .await
                .active_turn_id()
                .is_some_and(|turn_id| turn_id == payload.turn_id);
            if is_current {
                thread_watch_manager
                    .note_harness_phases(&conversation_id.to_string(), payload.phases)
                    .await;
            }
        }
        EventMsg::TurnStarted(payload) => {
            announce_turn_started(
                payload,
                conversation_id,
                &outgoing,
                &thread_state,
                &thread_watch_manager,
            )
            .await;
        }
        EventMsg::TurnComplete(event) => {
            settle_completed_turn(
                event,
                event_turn_id,
                conversation_id,
                &outgoing,
                &thread_state,
                &thread_watch_manager,
                queue_pause_error.as_ref(),
            )
            .await;
        }
        EventMsg::McpStartupUpdate(update) => {
            publish_mcp_startup_update(update, conversation_id, &outgoing).await;
        }
        EventMsg::McpStartupComplete(completed) => {
            publish_mcp_startup_complete(completed, conversation_id, &outgoing).await;
        }
        EventMsg::Warning(warning_event) => {
            let notification = WarningNotification {
                thread_id: Some(conversation_id.to_string()),
                message: warning_event.message,
            };
            outgoing
                .send_server_notification(ServerNotification::Warning(notification))
                .await;
        }
        EventMsg::ModelReroute(event) => {
            publish_model_reroute(event, event_turn_id, conversation_id, &outgoing).await;
        }
        EventMsg::ModelVerification(event) => {
            publish_model_verification(event, event_turn_id, conversation_id, &outgoing).await;
        }
        EventMsg::TurnModerationMetadata(event) => {
            publish_moderation_metadata(event, event_turn_id, conversation_id, &outgoing).await;
        }
        EventMsg::SafetyBuffering(event) => {
            publish_safety_buffering(event, event_turn_id, conversation_id, &outgoing).await;
        }
        EventMsg::ApplyPatchApprovalRequest(event) => {
            request_file_change_approval(
                event,
                conversation_id,
                conversation,
                &outgoing,
                thread_state,
                &thread_watch_manager,
            )
            .await;
        }
        EventMsg::ExecApprovalRequest(event) => {
            request_command_approval(
                event,
                event_turn_id,
                conversation_id,
                conversation,
                &outgoing,
                thread_state,
                &thread_watch_manager,
            )
            .await;
        }
        EventMsg::RequestUserInput(request) => {
            request_user_input(
                request,
                conversation_id,
                conversation,
                outgoing,
                thread_state,
                &thread_watch_manager,
            )
            .await;
        }
        EventMsg::ElicitationRequest(request) => {
            request_elicitation(
                request,
                conversation_id,
                conversation,
                outgoing,
                thread_state,
                &thread_watch_manager,
            )
            .await;
        }
        EventMsg::RequestPermissions(request) => {
            request_permissions(
                request,
                conversation_id,
                conversation,
                outgoing,
                thread_state,
                &thread_watch_manager,
            )
            .await;
        }
        EventMsg::McpToolCallProgress(event) => {
            outgoing
                .send_server_notification(mcp_tool_call_progress_notification(
                    conversation_id,
                    event_turn_id,
                    event.call_id,
                    event.message,
                    event.progress,
                    event.total,
                ))
                .await;
        }
        msg @ (EventMsg::AgentMessageContentDelta(_)
        | EventMsg::ReasoningContentDelta(_)
        | EventMsg::ReasoningRawContentDelta(_)
        | EventMsg::AgentReasoningSectionBreak(_)) => {
            publish_item_delta(msg, &event_turn_id, conversation_id, &outgoing).await;
        }
        EventMsg::DeprecationNotice(event) => {
            let notification = DeprecationNoticeNotification {
                summary: event.summary,
                details: event.details,
            };
            outgoing
                .send_server_notification(ServerNotification::DeprecationNotice(notification))
                .await;
        }
        EventMsg::TokenCount(token_count_event) => {
            handle_token_count_event(conversation_id, event_turn_id, token_count_event, &outgoing)
                .await;
        }
        EventMsg::Error(event) => {
            report_error(
                event,
                &event_turn_id,
                conversation_id,
                &outgoing,
                &thread_state,
                &thread_watch_manager,
            )
            .await;
        }
        EventMsg::StreamError(event) => {
            report_stream_error(event, event_turn_id, conversation_id, &outgoing).await;
        }
        EventMsg::ItemStarted(event) => {
            publish_item_started(event, &event_turn_id, conversation_id, conversation, &outgoing).await;
        }
        EventMsg::ItemCompleted(event) => {
            publish_item_completed(
                event,
                &event_turn_id,
                conversation_id,
                &outgoing,
                command_output,
                &thread_manager,
                &thread_watch_manager,
            )
            .await;
        }
        msg @ (EventMsg::PatchApplyUpdated(_) | EventMsg::TerminalInteraction(_)) => {
            publish_item_update(msg, &event_turn_id, conversation_id, &outgoing).await;
        }
        EventMsg::HookStarted(event) => {
            publish_hook_started(event, conversation_id, &outgoing).await;
        }
        EventMsg::HookCompleted(event) => {
            publish_hook_completed(event, event_turn_id, conversation_id, &outgoing).await;
        }
        EventMsg::RawResponseItem(raw_response_item_event) => {
            maybe_emit_raw_response_item_completed(
                conversation_id,
                &event_turn_id,
                raw_response_item_event.item,
                &outgoing,
            )
            .await;
        }
        EventMsg::ExecCommandOutputDelta(exec_command_output_delta_event) => {
            if let Some(notification) =
                command_output.push(conversation_id, event_turn_id, exec_command_output_delta_event)
            {
                outgoing.send_server_notification(notification).await;
            }
        }
        EventMsg::TurnAborted(event) => {
            settle_aborted_turn(
                event,
                event_turn_id,
                conversation_id,
                &outgoing,
                &thread_state,
                &thread_watch_manager,
                queue_pause_error.as_ref(),
            )
            .await;
        }
        EventMsg::ThreadRolledBack(_rollback_event) => {
            answer_rollback(
                conversation_id,
                &conversation,
                &outgoing,
                &thread_state,
                &thread_watch_manager,
                &thread_list_state_permit,
            )
            .await;
        }
        EventMsg::ThreadSettingsApplied(event) => {
            publish_applied_settings(
                event,
                &event_turn_id,
                conversation_id,
                &outgoing,
                &thread_state,
            )
            .await;
        }
        EventMsg::TurnDiff(turn_diff_event) => {
            handle_turn_diff(conversation_id, &event_turn_id, turn_diff_event, &thread_state, &outgoing).await;
        }
        EventMsg::PlanUpdate(plan_update_event) => {
            handle_turn_plan_update(
                conversation_id,
                &event_turn_id,
                plan_update_event,
                &thread_state,
                &outgoing,
            )
            .await;
        }
        EventMsg::ShutdownComplete => {
            thread_watch_manager
                .note_thread_shutdown(&conversation_id.to_string())
                .await;
        }

        EventMsg::ImportedTurnClosed(_) | EventMsg::SessionConfigured(_) => {
            // Rollout-only terminal and session initialization have no direct v2
            // notification here. Keep the match exhaustive for new live events.
        }
    }
}
