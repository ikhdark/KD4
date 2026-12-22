use super::*;
use codex_protocol::error::Result as CodexResult;
use crate::session::SteerInputError;
use crate::session::TurnInput;
use crate::session::session::SessionSettingsUpdate;
use codex_protocol::protocol::ThreadSettingsOverrides;
use crate::session::input_receipts::UserInputIdentity;

pub async fn update_thread_settings(
    sess: &Arc<Session>,
    sub_id: String,
    thread_settings: ThreadSettingsOverrides,
) {
    let updates = thread_settings_update(thread_settings);
    match sess.update_settings_durable(&updates).await {
        Ok(msg) => {
            sess.select_reasoning_effort_for_unsampled_turn().await;
            let event = Event { id: sub_id, msg };
            sess.send_event_raw_with_persistence(event, /*persist*/ false)
                .await;
        }
        Err(err) => {
            let codex_error_info = match &err {
                crate::session::ThreadSettingsUpdateError::Invalid(_) => CodexErrorInfo::BadRequest,
                crate::session::ThreadSettingsUpdateError::Persistence(_) => {
                    CodexErrorInfo::InternalServerError
                }
            };
            // This error settles the settings request, not the current
            // turn. Rollout records do not retain the submission ID.
            sess.send_event_raw_with_persistence(
                Event {
                    id: sub_id,
                    msg: EventMsg::Error(ErrorEvent {
                        message: err.to_string(),
                        codex_error_info: Some(codex_error_info),
                    }),
                },
                /*persist*/ false,
            )
            .await;
        }
    }
}

fn thread_settings_update(
    thread_settings: ThreadSettingsOverrides,
) -> SessionSettingsUpdate {
    let ThreadSettingsOverrides {
        open_remote_project: _,
        cwd,
        workspace_roots,
        profile_workspace_roots,
        approval_policy,
        permission_profile,
        active_permission_profile,
        windows_sandbox_level,
        model,
        effort,
        summary,
        service_tier,
        personality,
    } = thread_settings;
    SessionSettingsUpdate {
        cwd,
        workspace_roots,
        profile_workspace_roots,
        approval_policy,
        permission_profile,
        active_permission_profile,
        windows_sandbox_level,
        model,
        reasoning_effort: effort,
        reasoning_summary: summary,
        service_tier,
        personality,
        ..Default::default()
    }
}

/// Preparation owns the acknowledgement after it leaves the pending map.
/// Cancelling that future must reject the start rather than drop its reply.
struct TurnStartAdmission(
    Option<tokio::sync::oneshot::Sender<CodexResult<()>>>,
    tokio_util::sync::CancellationToken,
);

impl TurnStartAdmission {
    fn send(mut self, result: CodexResult<()>) -> Result<(), CodexResult<()>> {
        // Only `send` and `Drop` take the sender, so it is present here.
        match self.0.take() {
            Some(sender) => sender.send(result),
            None => Err(result),
        }
    }
}

impl Drop for TurnStartAdmission {
    fn drop(&mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(Err(CodexErr::TurnAborted));
        }
    }
}

pub(in crate::session) async fn user_input_or_turn_inner(
    sess: &Arc<Session>,
    sub_id: String,
    op: Op,
    client_user_message_id: Option<String>,
) {
    let Op::UserInput {
        items,
        final_output_json_schema,
        allow_no_prose,
        responsesapi_client_metadata,
        additional_context,
        thread_settings,
    } = op
    else {
        unreachable!();
    };

    // App-server turn/start submissions register a one-shot admission before
    // enqueueing. Holding this guard through task installation makes the
    // active-turn check and the reserved-ID start one atomic admission.
    let Ok(task_start_permit) = sess.task_start_gate.acquire().await else {
        unreachable!("session-owned task-start semaphore is never closed");
    };
    let mut start_only_admission = {
        let mut task_start = sess.task_start_state.lock().await;
        match task_start.pending_start_only_admissions.remove(&sub_id) {
            Some((admission, cancellation)) => Some((
                task_start_permit,
                TurnStartAdmission(Some(admission), cancellation),
            )),
            None => {
                drop(task_start_permit);
                None
            }
        }
    };
    if start_only_admission.as_ref().is_some_and(|(_, admission)| admission.1.is_cancelled()) {
        if let Some((permit, admission)) = start_only_admission.take() {
            drop(permit);
            let _ = admission.send(Err(CodexErr::TurnAborted));
        }
        return;
    }
    if start_only_admission.is_some() && sess.active_turn.lock().await.is_some() {
        if let Some((task_start_permit, admission)) = start_only_admission.take() {
            drop(task_start_permit);
            let _ = admission.send(Err(CodexErr::InvalidRequest(
                "a turn is already active".to_string(),
            )));
        }
        return;
    }

    let final_output_json_schema = match final_output_json_schema
        .map(crate::session::turn_context::PreparedOutputSchema::prepare)
        .transpose()
    {
        Ok(schema) => Some(schema),
        Err(message) => {
            let error = CodexErr::InvalidRequest(message);
            if let Some((permit, admission)) = start_only_admission.take() {
                drop(permit);
                let _ = admission.send(Err(error));
            } else {
                sess.send_event_raw_without_materializing_rollout(Event {
                    id: sub_id,
                    msg: EventMsg::Error(error.to_error_event(None)),
                })
                .await;
            }
            return;
        }
    };
    let open_project = thread_settings.open_remote_project;
    if open_project {
        // Check under the same start gate as task installation. Never rebase
        // existing conversation history onto a different project's files.
        let fresh_root = {
            let state = sess.state.lock().await;
            !state.session_configuration.session_source.is_non_root_agent()
                && !state.history.raw_items().iter().any(is_user_turn_boundary)
        };
        if !fresh_root || start_only_admission.is_none() {
            if let Some((permit, admission)) = start_only_admission.take() {
                drop(permit);
                let _ = admission.send(Err(CodexErr::InvalidRequest(
                    "Send /project as the first message in a new chat. This chat has not moved.".into(),
                )));
            }
            return;
        }
    }
    let emit_thread_settings_applied = thread_settings != ThreadSettingsOverrides::default();
    let updates = if emit_thread_settings_applied {
        thread_settings_update(thread_settings)
    } else {
        SessionSettingsUpdate::default()
    };
    let mut session_configuration = match sess.apply_turn_settings(&sub_id, &updates).await {
        Ok(session_configuration) => session_configuration,
        Err(err) => {
            // apply_turn_settings already emits the error event.
            if let Some((task_start_permit, admission)) = start_only_admission.take() {
                drop(task_start_permit);
                let _ = admission.send(Err(err));
            }
            return;
        }
    };
    let initial_settings_persisted = match sess
        .persist_thread_settings_snapshot_if_unmaterialized()
        .await
    {
        Ok(persisted) => persisted,
        Err(err) => {
            let message = format!("failed to persist initial thread settings: {err}");
            sess.send_event_raw_without_materializing_rollout(Event {
                id: sub_id.clone(),
                msg: EventMsg::Error(ErrorEvent {
                    message: message.clone(),
                    codex_error_info: Some(CodexErrorInfo::InternalServerError),
                }),
            })
            .await;
            if let Some((task_start_permit, admission)) = start_only_admission.take() {
                drop(task_start_permit);
                let _ = admission.send(Err(CodexErr::Fatal(message)));
            }
            return;
        }
    };
    if emit_thread_settings_applied {
        sess.send_event_raw_with_persistence(
            Event {
                id: sub_id.clone(),
                msg: sess.thread_settings_applied_event().await,
            },
            !initial_settings_persisted,
        )
        .await;
    }
    let items = if start_only_admission.is_some() {
        items
    } else {
        match sess
            .steer_input(
                items,
                additional_context.clone(),
                /*expected_turn_id*/ None,
                client_user_message_id.clone(),
                responsesapi_client_metadata.clone(),
            )
            .await
        {
            Ok(_) => return,
            Err(SteerInputError::NoActiveTurn(items)) => items,
            Err(err) => {
                // This settles the rejected submission, not the running
                // turn. As for settings rejection, do not replay it as a
                // turn-scoped failure after the envelope is stripped.
                sess.send_event_raw_with_persistence(
                    Event {
                        id: sub_id,
                        msg: EventMsg::Error(err.to_error_event()),
                    },
                    /*persist*/ false,
                )
                .await;
                return;
            }
        }
    };

    // A fresh top-level user turn gets a new launch scope. Child input and
    // resumed/internal contexts keep the captured root turn and shared ledger
    // unless an admitted turn start adopts their root's current turn for a
    // follow-up sent under it.
    if !session_configuration.session_source.is_non_root_agent() {
        session_configuration.validation_root_turn = Some((sess.thread_id().to_string(), sub_id.clone()));
        session_configuration.validation_attempts.clear();
    }

    let current_context = match sess
        .new_turn_from_configuration(
            sub_id.clone(),
            session_configuration,
            final_output_json_schema,
        )
        .await
    {
        Ok(context) => context,
        Err(error) => {
            if let Some((permit, admission)) = start_only_admission.take() {
                drop(permit);
                let _ = admission.send(Err(error));
            } else {
                sess.send_event_raw_without_materializing_rollout(Event {
                    id: sub_id,
                    msg: EventMsg::Error(error.to_error_event(None)),
                })
                .await;
            }
            return;
        }
    };
    sess.maybe_emit_model_warnings_for_turn(current_context.as_ref())
        .await;
    if open_project {
        current_context.extension_data.insert(crate::session::turn::OpenedRemoteProject);
    }
    if allow_no_prose && current_context.final_output_json_schema.is_none() {
        current_context
            .extension_data
            .insert(crate::session::turn::NoProseAuthorization);
    }
    if let Some(responsesapi_client_metadata) = responsesapi_client_metadata {
        current_context
            .turn_metadata_state
            .set_responsesapi_client_metadata(responsesapi_client_metadata);
    }
    // Prompt telemetry is emitted only after UserPromptSubmit inspection accepts the
    // input (session/turn/input.rs inspect_inputs), so rejected prompts are never exported.
    sess.refresh_mcp_servers_if_requested(&current_context)
        .await;
    let prepared = async {
        Session::validate_attachments(&items)?;
        let context = sess.recoverable_additional_context(additional_context).await?;
        Ok::<_, CodexErr>((items, context))
    }.await;
    let (items, additional_context) = match prepared {
        Ok(values) => values,
        Err(error) => {
            sess.send_event_raw(Event {
                id: sub_id.clone(),
                msg: EventMsg::Error(ErrorEvent {
                    message: error.to_string(),
                    codex_error_info: Some(CodexErrorInfo::InternalServerError),
                }),
            })
            .await;
            if let Some((permit, admission)) = start_only_admission.take() {
                drop(permit);
                let _ = admission.send(Err(error));
            }
            return;
        }
    };
    let receipt = if start_only_admission
        .as_ref()
        .is_some_and(|(_, admission)| !admission.1.is_cancelled())
    {
        match sess
            .accept_start_receipt(&sub_id, client_user_message_id.as_deref(), &items, &additional_context)
            .await
        {
            Ok(receipt) => receipt,
            Err(error) => {
                if let Some((permit, admission)) = start_only_admission.take() {
                    drop(permit);
                    let _ = admission.send(Err(error));
                }
                return;
            }
        }
    } else {
        None
    };
    let start_fence = start_only_admission.as_ref().map(|(_, admission)| crate::session::input_queue::StartInputFence {
        turn_id: sub_id.clone(), cancellation: admission.1.clone(),
    });
    let mut task_input = vec![TurnInput::AdditionalContext { values: additional_context, start_fence: start_fence.clone() }];
    if !items.is_empty() {
        task_input.push(TurnInput::UserInput {
            content: items,
            identity: match receipt {
                Some(receipt) => UserInputIdentity::Receipted(receipt),
                None => UserInputIdentity::Unreceipted(client_user_message_id),
            },
            start_fence,
        });
    }
    if let Some((task_start_permit, admission)) = start_only_admission.take() {
        if admission.1.is_cancelled() {
            drop(task_start_permit);
            let _ = admission.send(Err(CodexErr::TurnAborted));
            return;
        }
        let result = sess
            .start_task_with_admission(
                &task_start_permit,
                current_context,
                task_input,
                crate::tasks::RegularTask::new(),
            )
            .await;
        drop(task_start_permit);
        let _ = admission.send(result);
    } else {
        sess.spawn_task(
            current_context,
            task_input,
            crate::tasks::RegularTask::new(),
        )
        .await;
    }
}
