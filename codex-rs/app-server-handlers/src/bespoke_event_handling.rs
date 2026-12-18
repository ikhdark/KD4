//! Translate core events in listener order. The match coordinates turn state and
//! publication; client replies, command decoding and terminal effects have separate owners.

mod client_responses;
mod command_output;
mod turn_events;

pub(crate) use self::client_responses::with_startup_mcp_elicitation;
pub(crate) use self::command_output::CommandOutputDecoder;

use self::client_responses::McpElicitationResponseMode;
use self::client_responses::PendingRequestPermissionsResponse;
use self::client_responses::mcp_server_elicitation_response_from_client_result;
use self::client_responses::on_command_execution_request_approval_response;
use self::client_responses::on_file_change_request_approval_response;
use self::client_responses::on_mcp_server_elicitation_response;
use self::client_responses::on_request_permissions_response;
use self::client_responses::on_request_user_input_response;
use self::client_responses::recommended_user_input_response;
use self::client_responses::request_user_input_response_from_client_result;
use self::turn_events::apply_canonical_item_completed_side_effects;
use self::turn_events::handle_error_notification;
use self::turn_events::handle_thread_rollback_failed;
use self::turn_events::handle_token_count_event;
use self::turn_events::handle_turn_complete;
use self::turn_events::handle_turn_diff;
use self::turn_events::handle_turn_interrupted;
use self::turn_events::handle_turn_plan_update;
use self::turn_events::maybe_emit_raw_response_item_completed;
use self::turn_events::respond_to_pending_interrupts;
use self::turn_events::thread_rollback_response_from_stored_thread;

use crate::error_code::internal_error;
use crate::outgoing_message::ThreadScopedOutgoingMessageSender;
use crate::request_processors::thread_settings_from_core_snapshot;
use crate::thread_state::ThreadState;
use crate::thread_state::resolve_server_request_on_thread_listener;
use crate::thread_status::ThreadWatchManager;
use codex_app_server_protocol_types::AdditionalPermissionProfile as V2AdditionalPermissionProfile;
use codex_app_server_protocol_types::CodexErrorInfo as V2CodexErrorInfo;
use codex_app_server_protocol_types::CommandExecutionApprovalDecision;
use codex_app_server_protocol_types::CommandExecutionRequestApprovalParams;
use codex_app_server_protocol_types::DeprecationNoticeNotification;
use codex_app_server_protocol_types::DynamicToolCallParams;
use codex_app_server_protocol_types::ErrorNotification;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::ExecPolicyAmendment as V2ExecPolicyAmendment;
use codex_app_server_protocol_types::FileChangeRequestApprovalParams;
use codex_app_server_protocol_types::HookCompletedNotification;
use codex_app_server_protocol_types::HookStartedNotification;
use codex_app_server_protocol_types::McpServerElicitationRequestParams;
use codex_app_server_protocol_types::McpServerStartupCompletedNotification;
use codex_app_server_protocol_types::McpServerStartupFailure;
use codex_app_server_protocol_types::McpServerStartupState;
use codex_app_server_protocol_types::McpServerStatusUpdatedNotification;
use codex_app_server_protocol_types::McpToolCallProgressNotification;
use codex_app_server_protocol_types::ModelReroutedNotification;
use codex_app_server_protocol_types::ModelSafetyBufferingUpdatedNotification;
use codex_app_server_protocol_types::ModelVerificationNotification;
use codex_app_server_protocol_types::NetworkApprovalContext as V2NetworkApprovalContext;
use codex_app_server_protocol_types::NetworkPolicyAmendment as V2NetworkPolicyAmendment;
use codex_app_server_protocol_types::PermissionsRequestApprovalParams;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ServerRequestPayload;
use codex_app_server_protocol_types::ThreadSettingsUpdateRejectedNotification;
use codex_app_server_protocol_types::ThreadSettingsUpdatedNotification;
use codex_app_server_protocol_types::ToolRequestUserInputOption;
use codex_app_server_protocol_types::ToolRequestUserInputParams;
use codex_app_server_protocol_types::ToolRequestUserInputQuestion;
use codex_app_server_protocol_types::Turn;
use codex_app_server_protocol_types::TurnError;
use codex_app_server_protocol_types::TurnItemsView;
use codex_app_server_protocol_types::TurnModerationMetadataNotification;
use codex_app_server_protocol_types::TurnStartedNotification;
use codex_app_server_protocol_types::TurnStatus;
use codex_app_server_protocol_types::WarningNotification;
use codex_app_server_protocol_projection::item_event_to_server_notification;
use codex_app_server_protocol_projection::stream_item_event_to_server_notification;
use codex_core::CodexThread;
use codex_protocol::protocol::AgentStatus;
use codex_core::ThreadManager;
use codex_protocol::ThreadId;
use codex_protocol::items::TurnItem as CoreTurnItem;
use codex_protocol::protocol::CodexErrorInfo as CoreCodexErrorInfo;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::ExecApprovalRequestEvent;
use codex_protocol::protocol::Op;
use codex_protocol::request_user_input::RequestUserInputDisposition;
use codex_protocol::request_user_input::RequestUserInputResponse as CoreRequestUserInputResponse;
use codex_utils_path_uri::PathUri;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tracing::error;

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
#[expect(
    clippy::await_holding_invalid_type,
    reason = "Rollback responses hold the thread-list mutation permit while capturing a coherent thread view"
)]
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
            // While not technically necessary as it was already done on TurnComplete, be extra cautios and abort any pending server requests.
            outgoing.abort_pending_server_requests().await;
            thread_watch_manager
                .note_turn_started(&conversation_id.to_string())
                .await;
            let turn = {
                let state = thread_state.lock().await;
                let mut turn = state.active_turn_snapshot().unwrap_or_else(|| Turn {
                    id: payload.turn_id.clone(),
                    items: Vec::new(),
                    items_view: TurnItemsView::NotLoaded,
                    error: None,
                    status: TurnStatus::InProgress,
                    started_at: payload.started_at,
                    completed_at: None,
                    duration_ms: None,
                    timing: None,
                    surfaced_result: None,
                });
                turn.items.clear();
                turn.items_view = TurnItemsView::NotLoaded;
                turn
            };
            let notification = TurnStartedNotification {
                thread_id: conversation_id.to_string(),
                turn,
            };
            outgoing
                .send_server_notification(ServerNotification::TurnStarted(notification))
                .await;
        }
        EventMsg::TurnComplete(turn_complete_event) => {
            let (is_current, turn_failed) = {
                let state = thread_state.lock().await;
                (
                    state.is_current_summary_turn(&event_turn_id),
                    turn_complete_event.error.is_some()
                        || state
                            .turn_summary_for(&event_turn_id)
                            .is_some_and(|summary| summary.last_error.is_some()),
                )
            };
            if is_current {
                outgoing.abort_pending_server_requests().await;
            }
            respond_to_pending_interrupts(
                &thread_state,
                &outgoing,
                &event_turn_id,
                queue_pause_error.as_ref(),
            )
            .await;
            handle_turn_complete(
                conversation_id,
                event_turn_id,
                turn_complete_event,
                &outgoing,
                &thread_state,
            )
            .await;
            // Zero running turns now implies terminal dispatch has registered
            // its physical-write receipts. Host shutdown settles those before
            // closing established transports.
            if is_current {
                thread_watch_manager
                    .note_turn_completed(&conversation_id.to_string(), turn_failed)
                    .await;
            }
        }
        EventMsg::McpStartupUpdate(update) => {
            let (status, error) = match update.status {
                codex_protocol::protocol::McpStartupStatus::Starting => {
                    (McpServerStartupState::Starting, None)
                }
                codex_protocol::protocol::McpStartupStatus::Ready => {
                    (McpServerStartupState::Ready, None)
                }
                codex_protocol::protocol::McpStartupStatus::Failed { error, .. } => {
                    (McpServerStartupState::Failed, Some(error))
                }
                codex_protocol::protocol::McpStartupStatus::Cancelled => {
                    (McpServerStartupState::Cancelled, None)
                }
            };
            let notification = McpServerStatusUpdatedNotification {
                thread_id: Some(conversation_id.to_string()),
                startup_attempt_id: update.startup_attempt_id,
                refresh_id: update.refresh_id,
                name: update.server,
                status,
                error,
            };
            outgoing
                .send_server_notification(ServerNotification::McpServerStatusUpdated(notification))
                .await;
        }
        EventMsg::McpStartupComplete(completed) => {
            let notification = McpServerStartupCompletedNotification {
                thread_id: Some(conversation_id.to_string()),
                startup_attempt_id: completed.startup_attempt_id,
                refresh_id: completed.refresh_id,
                ready: completed.ready,
                failed: completed
                    .failed
                    .into_iter()
                    .map(|failure| McpServerStartupFailure {
                        server: failure.server,
                        error: failure.error,
                    })
                    .collect(),
                cancelled: completed.cancelled,
            };
            outgoing
                .send_server_notification(ServerNotification::McpServerStartupCompleted(
                    notification,
                ))
                .await;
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
            let notification = ModelReroutedNotification {
                thread_id: conversation_id.to_string(),
                turn_id: event_turn_id.clone(),
                from_model: event.from_model,
                to_model: event.to_model,
                reason: event.reason.into(),
            };
            outgoing
                .send_server_notification(ServerNotification::ModelRerouted(notification))
                .await;
        }
        EventMsg::ModelVerification(event) => {
            let notification = ModelVerificationNotification {
                thread_id: conversation_id.to_string(),
                turn_id: event_turn_id.clone(),
                verifications: event.verifications.into_iter().map(Into::into).collect(),
            };
            outgoing
                .send_server_notification(ServerNotification::ModelVerification(notification))
                .await;
        }
        EventMsg::TurnModerationMetadata(event) => {
            let notification = TurnModerationMetadataNotification {
                thread_id: conversation_id.to_string(),
                turn_id: event_turn_id.clone(),
                metadata: event.metadata,
            };
            outgoing
                .send_server_notification(ServerNotification::TurnModerationMetadata(notification))
                .await;
        }
        EventMsg::SafetyBuffering(event) => {
            let notification = ModelSafetyBufferingUpdatedNotification {
                thread_id: conversation_id.to_string(),
                turn_id: event_turn_id.clone(),
                model: event.model,
                use_cases: event.use_cases,
                reasons: event.reasons,
                show_buffering_ui: event.show_buffering_ui,
                faster_model: event.faster_model,
            };
            outgoing
                .send_server_notification(ServerNotification::ModelSafetyBufferingUpdated(
                    notification,
                ))
                .await;
        }
        EventMsg::ApplyPatchApprovalRequest(event) => {
            let permission_guard = thread_watch_manager
                .note_permission_requested(&conversation_id.to_string())
                .await;
            let item_id = event.call_id.clone();

            let params = FileChangeRequestApprovalParams {
                thread_id: conversation_id.to_string(),
                turn_id: event.turn_id.clone(),
                item_id: item_id.clone(),
                started_at_ms: event.started_at_ms,
                reason: event.reason.clone(),
                grant_root: event.grant_root.clone(),
            };
            let (pending_request_id, rx) = outgoing
                .send_request(ServerRequestPayload::FileChangeRequestApproval(params))
                .await;
            tokio::spawn(async move {
                on_file_change_request_approval_response(
                    item_id,
                    pending_request_id,
                    rx,
                    conversation,
                    thread_state.clone(),
                    permission_guard,
                )
                .await;
            });
        }
        EventMsg::ExecApprovalRequest(ev) => {
            let permission_guard = thread_watch_manager
                .note_permission_requested(&conversation_id.to_string())
                .await;
            let available_decisions = ev
                .effective_available_decisions()
                .into_iter()
                .map(CommandExecutionApprovalDecision::from)
                .collect::<Vec<_>>();
            let ExecApprovalRequestEvent {
                call_id,
                approval_id,
                turn_id,
                started_at_ms,
                command,
                cwd,
                reason,
                network_approval_context,
                proposed_execpolicy_amendment,
                proposed_network_policy_amendments,
                additional_permissions,
                parsed_cmd,
                ..
            } = ev;
            // Approval can be shown from its own request fields. A declined
            // request never starts an execution item; the command owner alone
            // publishes the execution lifecycle if a process is admitted.
            let network_approval_context =
                network_approval_context.map(V2NetworkApprovalContext::from);
            let (command, cwd, command_actions) = if network_approval_context.is_some() {
                (None, None, None)
            } else {
                let cwd = PathUri::from_abs_path(&cwd);
                (
                    Some(codex_app_server_protocol_types::command_display_string_for_path_uri(&command, &cwd)),
                    Some(cwd.clone().into()),
                    Some(codex_app_server_protocol_types::command_actions_for_path_uri(&parsed_cmd, &cwd)),
                )
            };
            let proposed_execpolicy_amendment_v2 =
                proposed_execpolicy_amendment.map(V2ExecPolicyAmendment::from);
            let proposed_network_policy_amendments_v2 =
                proposed_network_policy_amendments.map(|amendments| {
                    amendments
                        .into_iter()
                        .map(V2NetworkPolicyAmendment::from)
                        .collect()
                });
            let additional_permissions =
                additional_permissions.map(V2AdditionalPermissionProfile::from);

            let params = CommandExecutionRequestApprovalParams {
                thread_id: conversation_id.to_string(),
                turn_id: turn_id.clone(),
                item_id: call_id.clone(),
                started_at_ms,
                approval_id: approval_id.clone(),
                reason,
                network_approval_context,
                command,
                cwd,
                command_actions,
                additional_permissions,
                proposed_execpolicy_amendment: proposed_execpolicy_amendment_v2,
                proposed_network_policy_amendments: proposed_network_policy_amendments_v2,
                available_decisions: Some(available_decisions),
            };
            let (pending_request_id, rx) = outgoing
                .send_request(ServerRequestPayload::CommandExecutionRequestApproval(
                    params,
                ))
                .await;
            tokio::spawn(async move {
                on_command_execution_request_approval_response(
                    event_turn_id,
                    conversation_id,
                    approval_id,
                    call_id,
                    pending_request_id,
                    rx,
                    conversation,
                    thread_state.clone(),
                    permission_guard,
                )
                .await;
            });
        }
        EventMsg::RequestUserInput(request) => {
            let fallback = request
                .artifact_picker_timeout_ms
                .or(request.auto_resolution_ms)
                .and_then(|ms| {
                    recommended_user_input_response(&request.questions)
                        .map(|response| (Duration::from_millis(ms), response))
                });
            let user_input_guard = thread_watch_manager
                .note_user_input_requested(&conversation_id.to_string())
                .await;
            let questions = request
                .questions
                .into_iter()
                .map(|question| ToolRequestUserInputQuestion {
                    id: question.id,
                    header: question.header,
                    question: question.question,
                    is_other: question.is_other,
                    is_secret: question.is_secret,
                    options: question.options.map(|options| {
                        options
                            .into_iter()
                            .map(|option| ToolRequestUserInputOption {
                                label: option.label,
                                description: option.description,
                            })
                            .collect()
                    }),
                })
                .collect();
            let call_id = request.call_id.clone();
            let request_turn_id = request.turn_id.clone();
            let params = ToolRequestUserInputParams {
                thread_id: conversation_id.to_string(),
                turn_id: request.turn_id,
                item_id: request.call_id,
                questions,
                is_blocking: true,
                // The server owns the deadline; clients must not race it with
                // their own timeout or send defaults as human answers.
                auto_resolution_ms: None,
            };
            let picker_deadline = request
                .artifact_picker_timeout_ms
                .map(|ms| tokio::time::Instant::now() + Duration::from_millis(ms));
            let (pending_request_id, mut rx) = match picker_deadline {
                Some(deadline) => outgoing.send_artifact_picker(params, deadline).await,
                None => {
                    outgoing
                        .send_request(ServerRequestPayload::ToolRequestUserInput(params))
                        .await
                }
            };
            tokio::spawn(async move {
                let timeout = match (picker_deadline, fallback) {
                    (Some(deadline), fallback) => Some((
                        deadline,
                        fallback.map_or_else(
                            || CoreRequestUserInputResponse {
                                answers: HashMap::new(),
                                interrupted: false,
                                disposition: Some(RequestUserInputDisposition::TimedOut),
                            },
                            |(_, response)| response,
                        ),
                    )),
                    (None, Some((wait, response))) => {
                        Some((tokio::time::Instant::now() + wait, response))
                    }
                    (None, None) => None,
                };
                let response = match (timeout, pending_request_id.as_ref()) {
                    (Some((deadline, fallback)), Some(id)) => {
                        match tokio::time::timeout_at(deadline, &mut rx).await {
                            Ok(result) => request_user_input_response_from_client_result(result),
                            Err(_) if outgoing.cancel_request_sync(id) => Some(fallback),
                            // A reply or cancellation already owns the callback.
                            Err(_) => request_user_input_response_from_client_result(rx.await),
                        }
                    }
                    _ => request_user_input_response_from_client_result(rx.await),
                };
                on_request_user_input_response(
                    request_turn_id,
                    call_id,
                    pending_request_id,
                    response,
                    conversation,
                    thread_state,
                    user_input_guard,
                )
                .await;
            });
        }
        EventMsg::ElicitationRequest(request) => {
            let lifetime = conversation.mcp_elicitation_lifetime(&request.server_name, &request.id);
            if lifetime.as_ref().is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
                return;
            }
            let permission_guard = thread_watch_manager
                .note_permission_requested(&conversation_id.to_string())
                .await;
            let turn_id = match request.turn_id.clone() {
                Some(turn_id) => Some(turn_id),
                None => {
                    let state = thread_state.lock().await;
                    state.active_turn_id().map(str::to_owned)
                }
            };
            let server_name = request.server_name.clone();
            let response_mode = McpElicitationResponseMode::from(&request.request);
            let request_body = match request.request.try_into() {
                Ok(request_body) => request_body,
                Err(err) => {
                    error!(
                        error = %err,
                        server_name,
                        request_id = ?request.id,
                        "failed to parse typed MCP elicitation schema"
                    );
                    if let Err(err) = conversation
                        .submit(Op::ResolveElicitation {
                            server_name: request.server_name,
                            request_id: request.id,
                            decision: codex_protocol::approvals::ElicitationAction::Cancel,
                            content: None,
                            meta: None,
                            failure: None,
                        })
                        .await
                    {
                        error!("failed to submit ResolveElicitation: {err}");
                    }
                    return;
                }
            };
            let params = McpServerElicitationRequestParams {
                thread_id: conversation_id.to_string(),
                turn_id,
                server_name: request.server_name.clone(),
                request: request_body,
            };
            let (pending_request_id, rx) = outgoing
                .send_request(ServerRequestPayload::McpServerElicitationRequest(params))
                .await;
            tokio::spawn(async move {
                let result = tokio::select! {
                    biased;
                    () = async {
                        match lifetime {
                            Some(lifetime) => lifetime.cancelled().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        if let Some(pending_request_id) = pending_request_id {
                            outgoing.cancel_request_sync(&pending_request_id);
                            if let Err(error) = resolve_server_request_on_thread_listener(
                                &thread_state,
                                pending_request_id,
                            ).await {
                                error!(?error, "failed to retire a cancelled MCP elicitation");
                            }
                        }
                        return;
                    }
                    result = rx => result,
                };
                let response =
                    mcp_server_elicitation_response_from_client_result(result, response_mode);
                on_mcp_server_elicitation_response(
                    request.server_name,
                    request.id,
                    pending_request_id,
                    response,
                    conversation,
                    thread_state,
                    permission_guard,
                )
                .await;
            });
        }
        EventMsg::RequestPermissions(request) => {
            let permission_guard = thread_watch_manager
                .note_permission_requested(&conversation_id.to_string())
                .await;
            let requested_permissions = request.permissions.clone();
            let request_cwd = match request.cwd.clone() {
                Some(cwd) => cwd,
                None => conversation.config_snapshot().await.cwd().clone(),
            };
            let request_cwd_uri = PathUri::from_abs_path(&request_cwd);
            let params = PermissionsRequestApprovalParams {
                thread_id: conversation_id.to_string(),
                turn_id: request.turn_id.clone(),
                item_id: request.call_id.clone(),
                started_at_ms: request.started_at_ms,
                cwd: request_cwd,
                cwd_uri: request_cwd_uri.clone(),
                reason: request.reason,
                permissions: request.permissions.into(),
            };
            let (pending_request_id, rx) = outgoing
                .send_request(ServerRequestPayload::PermissionsRequestApproval(params))
                .await;
            let pending_response = PendingRequestPermissionsResponse {
                call_id: request.call_id,
                requested_permissions,
                request_cwd: request_cwd_uri,
                pending_request_id,
                outgoing,
                receiver: rx,
                request_permissions_guard: permission_guard,
            };
            tokio::spawn(async move {
                on_request_permissions_response(pending_response, conversation, thread_state).await;
            });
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
            let Some(mut notification) = stream_item_event_to_server_notification(
                msg,
                &conversation_id.to_string(),
                &event_turn_id,
            ) else {
                return;
            };
            if let ServerNotification::AgentMessageDelta(delta) = &mut notification
                && codex_protocol::timing::observations::enabled()
            {
                delta.source_occurrence = codex_protocol::timing::observations::record(
                    "output_emitted", &delta.thread_id, &delta.turn_id, &delta.item_id,
                    serde_json::json!({"method":"item/agentMessage/delta",
                        "utf16_units":delta.delta.encode_utf16().count()}),
                ).map(|receipt| receipt.id);
            }
            outgoing.send_server_notification(notification).await;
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
        EventMsg::Error(ev) => {
            let settings_update = thread_state
                .lock()
                .await
                .take_thread_settings_update(&event_turn_id);
            if let Some((connection_id, update_id)) = settings_update {
                outgoing
                    .send_experimental_notification_to_subscriber(
                        connection_id,
                        ServerNotification::ThreadSettingsUpdateRejected(
                            ThreadSettingsUpdateRejectedNotification {
                                thread_id: conversation_id.to_string(),
                                update_id,
                                message: ev.message,
                            },
                        ),
                    )
                    .await;
                return;
            }
            let message = ev.message.clone();
            let codex_error_info = ev.codex_error_info.clone();
            // If this error belongs to an in-flight `thread/rollback` request, fail that request
            // (and clear pending state) so subsequent rollbacks are unblocked.
            //
            // Don't send a notification for this error.
            if matches!(
                codex_error_info,
                Some(CoreCodexErrorInfo::ThreadRollbackFailed)
            ) {
                return handle_thread_rollback_failed(
                    conversation_id,
                    message,
                    &thread_state,
                    &outgoing,
                )
                .await;
            };

            if !ev.affects_turn_status() {
                return;
            }
            if thread_state
                .lock()
                .await
                .is_current_summary_turn(&event_turn_id)
            {
                thread_watch_manager
                    .note_system_error(&conversation_id.to_string())
                    .await;
            }

            let turn_error = TurnError {
                message: ev.message,
                codex_error_info: ev.codex_error_info.map(V2CodexErrorInfo::from),
                additional_details: None,
            };
            handle_error_notification(
                conversation_id,
                &event_turn_id,
                turn_error,
                &outgoing,
                &thread_state,
            )
            .await;
        }
        EventMsg::StreamError(ev) => {
            // We don't need to update the turn summary store for stream errors as they are intermediate error states for retries,
            // but we notify the client.
            let turn_error = TurnError {
                message: ev.message,
                codex_error_info: ev.codex_error_info.map(V2CodexErrorInfo::from),
                additional_details: ev.additional_details,
            };
            outgoing
                .send_server_notification(ServerNotification::Error(ErrorNotification {
                    error: turn_error,
                    will_retry: true,
                    thread_id: conversation_id.to_string(),
                    turn_id: event_turn_id.clone(),
                }))
                .await;
        }
        EventMsg::ItemStarted(event) => {
            let dynamic_tool_call_params = match &event.item {
                CoreTurnItem::DynamicToolCall(item)
                    if item.namespace.as_deref() == Some("codex.internal")
                        && item.tool == "code_mode_cell" =>
                {
                    None
                }
                CoreTurnItem::DynamicToolCall(item) => Some(DynamicToolCallParams {
                    thread_id: conversation_id.to_string(),
                    turn_id: event.turn_id.clone(),
                    call_id: item.id.clone(),
                    namespace: item.namespace.clone(),
                    tool: item.tool.clone(),
                    arguments: item.arguments.clone(),
                }),
                _ => None,
            };
            let notification = item_event_to_server_notification(
                EventMsg::ItemStarted(event),
                &conversation_id.to_string(),
                &event_turn_id,
            );
            outgoing.send_server_notification(notification).await;
            if let Some(params) = dynamic_tool_call_params {
                let turn_id = params.turn_id.clone();
                let call_id = params.call_id.clone();
                let (_pending_request_id, rx) = outgoing
                    .send_request(ServerRequestPayload::DynamicToolCall(params))
                    .await;
                tokio::spawn(async move {
                    crate::dynamic_tools::on_call_response(turn_id, call_id, rx, conversation)
                        .await;
                });
            }
        }
        EventMsg::ItemCompleted(event) => {
            if let CoreTurnItem::CommandExecution(item) = &event.item {
                command_output.finish(conversation_id, &event.turn_id, &item.id, &outgoing).await;
            }
            apply_canonical_item_completed_side_effects(
                &thread_manager,
                &thread_watch_manager,
                &event.item,
            )
            .await;
            let notification = item_event_to_server_notification(
                EventMsg::ItemCompleted(event),
                &conversation_id.to_string(),
                &event_turn_id,
            );
            outgoing.send_server_notification(notification).await;
        }
        msg @ (EventMsg::PatchApplyUpdated(_) | EventMsg::TerminalInteraction(_)) => {
            let notification = item_event_to_server_notification(
                msg,
                &conversation_id.to_string(),
                &event_turn_id,
            );
            outgoing.send_server_notification(notification).await;
        }
        EventMsg::HookStarted(event) => {
            let notification = match HookStartedNotification::new(
                conversation_id.to_string(),
                event.turn_id,
                event.run,
            ) {
                Ok(notification) => notification,
                Err(error) => {
                    tracing::warn!(%error, "not publishing invalid hook start");
                    return;
                }
            };
            outgoing
                .send_server_notification(ServerNotification::HookStarted(notification))
                .await;
        }
        EventMsg::HookCompleted(event) => {
            // The event's envelope is tied to its original turn, not to any
            // newer active turn in ThreadState.
            let turn_id = if event.run.scope == codex_protocol::protocol::HookScope::Turn {
                event
                    .turn_id
                    .filter(|turn_id| !turn_id.is_empty())
                    .or_else(|| (!event_turn_id.is_empty()).then_some(event_turn_id))
            } else {
                event.turn_id
            };
            let mut notification = match HookCompletedNotification::new(
                conversation_id.to_string(),
                turn_id,
                event.run,
            ) {
                Ok(notification) => notification,
                Err(error) => {
                    tracing::warn!(%error, "not publishing invalid hook completion");
                    return;
                }
            };
            if notification.run.output_exceeds_inline_limit() {
                let artifact_path = match serde_json::to_vec(&notification.run) {
                    Ok(bytes) => {
                        match codex_hooks::retain_hook_completion_output(conversation_id, &bytes)
                            .await
                        {
                            Ok(path) => Some(path),
                            Err(error) => {
                                tracing::warn!(
                                    thread_id = %conversation_id,
                                    run_id = %notification.run.id,
                                    error_kind = ?error.kind(),
                                    os_error = ?error.raw_os_error(),
                                    "could not retain hook completion for recovery"
                                );
                                None
                            }
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "could not serialize hook completion for recovery");
                        None
                    }
                };
                notification.run.omit_oversized_output(artifact_path);
            }
            outgoing
                .send_server_notification(ServerNotification::HookCompleted(notification))
                .await;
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
        // If this is a TurnAborted, reply to any pending interrupt requests.
        EventMsg::TurnAborted(turn_aborted_event) => {
            let is_current = thread_state
                .lock()
                .await
                .is_current_summary_turn(&event_turn_id);
            let reason = turn_aborted_event.reason.clone();
            if is_current {
                outgoing.abort_pending_server_requests().await;
            }
            respond_to_pending_interrupts(
                &thread_state,
                &outgoing,
                &event_turn_id,
                queue_pause_error.as_ref(),
            )
            .await;
            handle_turn_interrupted(
                conversation_id,
                event_turn_id,
                turn_aborted_event,
                &outgoing,
                &thread_state,
            )
            .await;
            // Preserve the same terminal-receipt barrier as normal completion.
            if is_current {
                thread_watch_manager
                    .note_turn_aborted(&conversation_id.to_string(), &reason)
                    .await;
            }
        }
        EventMsg::ThreadRolledBack(_rollback_event) => {
            let pending = {
                let mut state = thread_state.lock().await;
                state.take_pending_rollback()
            };

            if let Some(request_id) = pending {
                let delivery_key = thread_list_state_permit
                    .acquire_thread_delivery_key(conversation_id)
                    .await;
                let thread_list_state_guard = thread_list_state_permit.acquire().await;
                let fallback_cwd = conversation.config_snapshot().await.cwd().clone();
                let stored_thread = match conversation
                    .read_thread(
                        /*include_archived*/ true, /*include_history*/ true,
                    )
                    .await
                {
                    Ok(stored_thread) => stored_thread,
                    Err(err) => {
                        drop(thread_list_state_guard);
                        drop(delivery_key);
                        outgoing
                            .send_error(
                                request_id.clone(),
                                internal_error(format!(
                                    "failed to read thread {conversation_id} after rollback: {err}"
                                )),
                            )
                            .await;
                        return;
                    }
                };
                let loaded_status = thread_watch_manager
                    .loaded_status_for_thread(&conversation_id.to_string())
                    .await;
                // This immutable view is coherent now. Projection and transport
                // backpressure must not hold up other thread-list consumers.
                drop(thread_list_state_guard);
                drop(delivery_key);
                // Core rejects rollback with an active turn, but admits newer
                // work once the durable commit releases its task-start permit.
                let live_turn_id = if matches!(conversation.agent_status().await, AgentStatus::Running) {
                    conversation.active_turn_id().await
                } else {
                    None
                };
                let response = match thread_rollback_response_from_stored_thread(
                    stored_thread,
                    conversation.session_configured().session_id.to_string(),
                    &fallback_cwd,
                    loaded_status,
                    live_turn_id.as_deref(),
                ) {
                    Ok(response) => response,
                    Err(err) => {
                        outgoing
                            .send_error(request_id.clone(), internal_error(err))
                            .await;
                        return;
                    }
                };

                outgoing.send_response(request_id, response).await;
            }
        }
        EventMsg::ThreadSettingsApplied(thread_settings_event) => {
            let thread_settings =
                thread_settings_from_core_snapshot(thread_settings_event.thread_settings);
            let (changed, settings_update) = {
                let mut state = thread_state.lock().await;
                (
                    state.note_thread_settings(thread_settings.clone()),
                    state.take_thread_settings_update(&event_turn_id),
                )
            };
            let notification = ThreadSettingsUpdatedNotification {
                thread_id: conversation_id.to_string(),
                thread_settings,
                update_id: None,
            };
            if changed {
                outgoing
                    .send_server_notification(ServerNotification::ThreadSettingsUpdated(
                        notification.clone(),
                    ))
                    .await;
            }
            if let Some((connection_id, update_id)) = settings_update {
                outgoing
                    .send_experimental_notification_to_subscriber(
                        connection_id,
                        ServerNotification::ThreadSettingsUpdated(ThreadSettingsUpdatedNotification {
                            update_id: Some(update_id),
                            ..notification
                        }),
                    )
                    .await;
            }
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
