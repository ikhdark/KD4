use crate::request_processors::outcome::{PhaseOutcome, finish_phase};
use super::ParsedThreadId;
use super::ThreadRequestProcessor;
use super::pages::build_thread_resume_initial_turns_page;
use super::pages::normalize_thread_turns_status;
use super::pages::omit_initial_turn_timing;
use super::persisted_settings::persisted_permission_profile_for_config;
use super::persisted_settings::persisted_settings_fallback;
use super::persisted_settings::persisted_settings_override_mask;
use super::persisted_settings::seed_persisted_approval_policy;
use super::request_phase_observation;
use super::resume_live::RunningThreadResumeResult;
use super::resume_source::prepare_resume_response_history;
use super::resume_source::resume_parent_dependency;
use super::should_finalize_failed_thread_setup;
use super::thread_invalid_request;
use super::verify_prepared_thread_identity;
use codex_app_server_protocol_types::ThreadErrorReason;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use codex_protocol::persisted_thread_settings::reduce_persisted_thread_settings;
use crate::request_processors::AbsolutePathBuf;
use crate::request_processors::Arc;
use crate::request_processors::CodexErr;
use crate::request_processors::CodexThread;
use crate::request_processors::ConnectionRequestId;
use crate::request_processors::EnsureConversationListenerResult;
use crate::request_processors::InitialHistory;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::NewThread;
use crate::request_processors::Result;
use crate::request_processors::SessionConfiguredEvent;
use crate::request_processors::ThreadId;
use crate::request_processors::ThreadResumeParams;
use crate::request_processors::ThreadResumeResponse;
use crate::request_processors::ThreadStatus;
use crate::request_processors::config_errors::ConfigLoadResultExt;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use crate::request_processors::is_config_generation_changed;
use crate::request_processors::resolve_runtime_workspace_roots;
use crate::request_processors::send_thread_token_usage_update_to_connection;
use crate::request_processors::set_thread_status_and_interrupt_stale_turns;
use crate::request_processors::thread_access::set_app_server_client_info;
use crate::request_processors::thread_response_active_permission_profile;
use crate::request_processors::warn;

const MAX_THREAD_RESUME_CONFIG_ATTEMPTS: usize = 3;

impl ThreadRequestProcessor {
    async fn rollback_failed_resumed_thread(
        &self,
        thread_id: ThreadId,
        thread: &Arc<CodexThread>,
        was_already_running: bool,
    ) -> bool {
        if was_already_running {
            warn!(target: "codex_app_server_handlers::request_processors::thread_processor",
                "skipping rollback for failed resume of thread {thread_id}: the request reused an existing instance"
            );
            return false;
        }

        let rollback_succeeded = self
            .thread_manager
            .rollback_resumed_thread_spawn(thread_id, thread)
            .await;
        let still_loaded = if rollback_succeeded {
            None
        } else {
            self.thread_manager.get_thread(thread_id).await.ok()
        };
        if should_finalize_failed_thread_setup(rollback_succeeded, still_loaded.is_some()) {
            self.finalize_thread_teardown(thread_id).await;
        } else if still_loaded
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, thread))
        {
            warn!(target: "codex_app_server_handlers::request_processors::thread_processor", "skipping app-server cleanup for failed resume {thread_id}: retirement is unconfirmed");
        } else {
            warn!(target: "codex_app_server_handlers::request_processors::thread_processor",
                "skipping app-server cleanup for failed resume {thread_id}: a different thread instance is loaded under that id"
            );
        }
        rollback_succeeded
    }

    pub(crate) async fn thread_resume(
        &self,
        request_id: ConnectionRequestId,
        params: ThreadResumeParams,
        (app_server_client_name, app_server_client_version): (Option<String>, Option<String>),
        supports_openai_form_elicitation: bool,
        diagnostic_operation: Option<&str>,
        prepared_thread_id: Option<ThreadId>,
    ) -> Result<(), JSONRPCErrorError> {
        let mut config_attempt = 1;
        let mut retried_after_parent = false;
        loop {
            let result = self
                .thread_resume_attempt(
                    request_id.clone(),
                    params.clone(),
                    (app_server_client_name.clone(), app_server_client_version.clone()),
                    supports_openai_form_elicitation,
                    diagnostic_operation,
                    prepared_thread_id,
                )
                .await;
            match result {
                Err(error)
                    if is_config_generation_changed(&error)
                        && config_attempt < MAX_THREAD_RESUME_CONFIG_ATTEMPTS =>
                {
                    // Retry only before admission or after confirmed rollback.
                    // Each attempt reloads history and config with the original
                    // overrides; never retry a policy denial or an accepted resume.
                    warn!(target: "codex_app_server_handlers::request_processors::thread_processor", attempt = config_attempt, "configuration changed during thread/resume; retrying admission");
                    record_resume_restart(diagnostic_operation, ResumeRestart::ConfigurationGenerationChanged);
                    config_attempt += 1;
                }
                Err(error) if !retried_after_parent && params.history.is_none() => {
                    let Some(parent_id) = resume_parent_dependency(&error) else {
                        return Err(error);
                    };
                    if self.thread_manager.get_thread(parent_id).await.is_err() {
                        // The child failed before publication. Its attempt has
                        // released all permits, so the parent can finish even
                        // across a queued metadata mutation.
                        self.thread_list_state_permit
                            .wait_for_existing_resume(&parent_id.to_string())
                            .await;
                        if self.thread_manager.get_thread(parent_id).await.is_err() {
                            return Err(error);
                        }
                    }
                    record_resume_restart(diagnostic_operation, ResumeRestart::ParentRuntimeNowAvailable);
                    retried_after_parent = true;
                }
                result => return result,
            }
        }
    }

    async fn thread_resume_attempt(
        &self,
        request_id: ConnectionRequestId,
        mut params: ThreadResumeParams,
        (app_server_client_name, app_server_client_version): (Option<String>, Option<String>),
        supports_openai_form_elicitation: bool,
        diagnostic_operation: Option<&str>,
        prepared_thread_id: Option<ThreadId>,
    ) -> Result<(), JSONRPCErrorError> {
        let mut revalidation_restarts = 0;
        'resume: loop {
        let parsed_thread_id = ParsedThreadId::parse(&params.thread_id);
        if let Some(thread_id) = parsed_thread_id.valid()
            && self.pending_thread_unloads.contains(&thread_id).await
        {
            return Err(crate::request_processors::thread_lifecycle::thread_closing_error(thread_id));
        }

        // Use the outer queue's identity for the inner resume admission.
        // Preserve the existing path validation even if a loaded explicit ID
        // takes precedence; each subsequent read still verifies its own source.
        if params.history.is_none() && params.path.is_some() {
            self.read_stored_thread_for_resume(&parsed_thread_id, params.path.as_ref(), false)
                .await?;
        }
        let resume_identity = prepared_thread_id
            .or_else(|| parsed_thread_id.valid())
            .map(|id| id.to_string())
            .unwrap_or_else(|| params.thread_id.clone());
        let admission = request_phase_observation(diagnostic_operation, "thread_resume_state_admission");
        let mut _thread_list_state_permit = self
            .thread_list_state_permit
            .acquire_resume(resume_identity)
            .await;
        finish_phase(admission, PhaseOutcome::Acquired);
        let live_probe = request_phase_observation(diagnostic_operation, "thread_resume_live_probe");
        let live_result = self
            .resume_running_thread(
                &request_id,
                &params,
                &parsed_thread_id,
                app_server_client_name.clone(),
                app_server_client_version.clone(),
                prepared_thread_id,
            )
            .await;
        finish_phase(live_probe, PhaseOutcome::Returned.for_result(&live_result));
        match live_result {
            Ok(RunningThreadResumeResult::Handled) => return Ok(()),
            Ok(RunningThreadResumeResult::NotRunning) => {}
            Err(error) => {
                self.outgoing.send_error(request_id, error).await;
                return Ok(());
            }
        };

        // Cold history/config work is per-thread. Keep only its identity gate;
        // mutations can proceed, then the metadata fence below revalidates it.
        _thread_list_state_permit.release_state();
        // Core may borrow a runtime loaded while cold history/config were awaited.
        let running_resume_params = params.history.is_none().then(|| params.clone());
        let ThreadResumeParams {
            thread_id: _,
            dynamic_tool_executor,
            history,
            path,
            model,
            service_tier,
            cwd,
            runtime_workspace_roots,
            approval_policy,
            permissions,
            config: request_overrides,
            base_instructions,
            developer_instructions,
            personality,
            exclude_turns,
            initial_turns_page,
        } = params;
        let include_turns = !exclude_turns;

        let history_load = request_phase_observation(diagnostic_operation, "thread_resume_history_load");
        let resume_result = if let Some(history) = history {
            self.resume_thread_from_history(history)
                .await
                .map(|thread_history| (thread_history, None))
        } else {
            self.resume_thread_from_rollout(&parsed_thread_id, path.as_ref())
                .await
                .and_then(|(thread_history, stored_thread)| {
                    verify_prepared_thread_identity(prepared_thread_id, stored_thread.thread_id)?;
                    Ok((thread_history, Some(stored_thread)))
                })
        };
        finish_phase(history_load, PhaseOutcome::Loaded.for_result(&resume_result));
        let (thread_history, mut resume_source_thread) = match resume_result {
            Ok(value) => value,
            Err(error) => {
                self.outgoing.send_error(request_id, error).await;
                return Ok(());
            }
        };

        let persisted_fallback = resume_source_thread
            .as_ref()
            .map(persisted_settings_fallback)
            .unwrap_or_default();
        let reduced_settings = reduce_persisted_thread_settings(
            thread_history.get_rollout_items(),
            persisted_fallback.clone(),
        );
        let history_cwd = reduced_settings
            .cwd
            .as_ref()
            .map(AbsolutePathBuf::to_path_buf)
            .or_else(|| thread_history.session_cwd());
        let runtime_workspace_roots = runtime_workspace_roots.map(resolve_runtime_workspace_roots);
        let mut typesafe_overrides = self.build_thread_config_overrides(
            model,
            service_tier,
            cwd,
            runtime_workspace_roots,
            approval_policy,
            permissions,
            base_instructions,
            developer_instructions,
            personality,
        );
        let explicit_overrides = persisted_settings_override_mask(
            request_overrides.as_ref(),
            &typesafe_overrides,
            &self.config_manager.current_cli_overrides(),
        );
        seed_persisted_approval_policy(
            &mut typesafe_overrides,
            &reduced_settings,
            &explicit_overrides,
        );

        // Derive a Config using the same logic as new conversation, honoring overrides if provided.
        let config_phase = request_phase_observation(diagnostic_operation, "thread_resume_config_resolution");
        let policy_generation = self.config_manager.policy_generation();
        let config = self
            .config_manager
            .load_for_cwd_with_persisted_permissions(
                request_overrides,
                typesafe_overrides,
                history_cwd,
                persisted_permission_profile_for_config(&reduced_settings, &explicit_overrides),
            )
            .await
            .map_config_load_error();
        finish_phase(config_phase, PhaseOutcome::Loaded.for_result(&config));
        let config = config?;

        let response_history_build = request_phase_observation(diagnostic_operation, "thread_resume_history_projection");
        let project_history = |thread_history| {
            let page = initial_turns_page.clone();
            tokio::task::spawn_blocking(move || {
                let prepared = prepare_resume_response_history(thread_history, include_turns, page.as_ref())?;
                let paged_usage = if !include_turns && page.is_some() {
                    crate::request_processors::token_usage_replay::snapshot_without_turns(
                        prepared.0.get_rollout_items(),
                    )
                } else {
                    None
                };
                Ok::<_, JSONRPCErrorError>((prepared, paged_usage))
            })
        };
        let prepared = if include_turns
            || initial_turns_page.is_some()
            || matches!(&thread_history, InitialHistory::Forked(_))
        {
            project_history(thread_history)
            .await
            .map_err(|error| internal_error(format!("thread resume history projection failed: {error}")))
            .and_then(std::convert::identity)
        } else {
            prepare_resume_response_history(thread_history, include_turns, None)
                .map(|prepared| (prepared, None))
        };
        let ((thread_history, mut response_history, mut prepared_initial_turns_page), mut paged_usage) =
            match prepared {
                Ok(prepared) => prepared,
                Err(error) => {
                    self.outgoing.send_error(request_id, error).await;
                    return Ok(());
                }
            };
        finish_phase(response_history_build, PhaseOutcome::Prepared);
        let advisory_fence = request_phase_observation(diagnostic_operation, "thread_resume_state_reacquire");
        _thread_list_state_permit.reacquire_state().await;
        finish_phase(advisory_fence, PhaseOutcome::Acquired);
        if let Some(source) = resume_source_thread.as_ref() {
            let current = self
                .read_stored_thread_for_resume(&parsed_thread_id, path.as_ref(), false)
                .await?;
            verify_prepared_thread_identity(prepared_thread_id, current.thread_id)?;
            if source.thread_id != current.thread_id
                || source.rollout_path != current.rollout_path
                || source.updated_at != current.updated_at
                || source.project_id != current.project_id
                || persisted_fallback != persisted_settings_fallback(&current)
            {
                // Persisted sources come only from history-less requests, which
                // retain their parameters for this restart.
                let Some(retry_params) = running_resume_params else {
                    return Err(internal_error(
                        "persisted resume request was not retained for revalidation restart",
                    ));
                };
                params = retry_params;
                revalidation_restarts += 1;
                if revalidation_restarts >= 3 {
                    let mut error = invalid_request("thread changed repeatedly during resume; retry the request");
                    error.data = Some(serde_json::json!({"reason": "threadChanged"}));
                    return Err(error);
                }
                record_resume_restart(diagnostic_operation, ResumeRestart::StoredThreadRevalidationChanged);
                continue 'resume;
            }
            resume_source_thread = Some(current);
        }

        self.config_manager
            .validate_policy_generation(policy_generation)
            .map_config_load_error()?;
        let activation_phase = request_phase_observation(diagnostic_operation, "thread_resume_runtime_activation");
        let activation_result = crate::bespoke_event_handling::with_startup_mcp_elicitation(
            Arc::clone(&self.outgoing),
            request_id.connection_id,
            self.thread_manager.resume_thread_with_history_and_settings(
                config,
                thread_history,
                self.auth_manager.clone(),
                self.outgoing.request_trace_context(&request_id).await,
                supports_openai_form_elicitation,
                codex_core::ThreadSettingsReconstruction {
                    fallback: persisted_fallback,
                    explicit_overrides,
                    precomputed: Some(reduced_settings),
                },
            ),
        )
        .await;
        finish_phase(activation_phase, PhaseOutcome::Returned.for_result(&activation_result));
        match activation_result {
            Ok(NewThread {
                thread_id,
                thread: codex_thread,
                session_configured,
                was_already_running,
            }) => {
                if !was_already_running
                    && let Err(error) = self
                        .config_manager
                        .validate_policy_generation(policy_generation)
                        .map_config_load_error()
                {
                    if !self.rollback_failed_resumed_thread(
                        thread_id,
                        &codex_thread,
                        was_already_running,
                    )
                    .await {
                        return Err(internal_error(format!(
                            "{message}; failed to roll back resumed thread {thread_id}; admission was not retried",
                            message = error.message,
                        )));
                    }
                    return Err(error);
                }
                if was_already_running {
                    let Some(live_params) = running_resume_params else {
                        self.outgoing.send_error(request_id, invalid_request(
                            "cannot replace a running thread's history",
                        )).await;
                        return Ok(());
                    };
                    match self.resume_running_thread(
                        &request_id,
                        &live_params,
                        &parsed_thread_id,
                        app_server_client_name.clone(),
                        app_server_client_version.clone(),
                        prepared_thread_id,
                    ).await {
                        Ok(RunningThreadResumeResult::Handled) => {}
                        Ok(RunningThreadResumeResult::NotRunning) => {
                            // The live owner may have retired an idle cache for
                            // overrides. Restart cold preparation with fresh history;
                            // leaving this iteration releases its list-state permit.
                            record_resume_restart(diagnostic_operation, ResumeRestart::BorrowedRuntimeNotAvailable);
                            params = live_params;
                            continue 'resume;
                        }
                        Err(error) => self.outgoing.send_error(request_id, error).await,
                    }
                    return Ok(());
                }
                if let Err(err) = set_app_server_client_info(
                    codex_thread.as_ref(),
                    app_server_client_name,
                    app_server_client_version,
                )
                .await
                {
                    self.rollback_failed_resumed_thread(
                        thread_id,
                        &codex_thread,
                        was_already_running,
                    )
                    .await;
                    self.outgoing.send_error(request_id, err).await;
                    return Ok(());
                }
                let instruction_sources = codex_thread.legacy_instruction_sources().await;
                let SessionConfiguredEvent { rollout_path, .. } = session_configured;
                match self
                    .ensure_conversation_listener(thread_id, request_id.connection_id, false)
                    .await
                {
                    Ok(EnsureConversationListenerResult::Attached) => {}
                    Ok(EnsureConversationListenerResult::ConnectionClosed) => {
                        crate::request_processors::thread_lifecycle::supervise_unsubscribed_thread(
                            self.listener_task_context(), thread_id, Arc::clone(&codex_thread),
                        ).await?;
                        return Ok(());
                    }
                    Err(error) => {
                        self.rollback_failed_resumed_thread(
                            thread_id,
                            &codex_thread,
                            was_already_running,
                        )
                        .await;
                        self.outgoing.send_error(request_id, error).await;
                        return Ok(());
                    }
                }

                let response_projection = request_phase_observation(diagnostic_operation, "thread_resume_response_projection");
                let response_thread = async {
                    // The writer validated the prepared prefix before activation.
                    // Recovery may then have appended turns, items or terminal
                    // events. Refresh the page, its cursor and usage together.
                    if resume_source_thread.is_some()
                        && (include_turns || initial_turns_page.is_some())
                        && let Some(history) = codex_thread.history_after_startup_recovery()
                            .await.map_err(|error| format!("could not read recovered history: {error}"))?
                    {
                        let recovered = InitialHistory::Resumed(crate::request_processors::ResumedHistory {
                            conversation_id: thread_id,
                            history: Arc::new(history.items),
                            rollout_path: rollout_path.clone(),
                            diagnostic_origins: history.diagnostic_origins,
                        });
                        let ((_, response, page), usage) = project_history(recovered)
                            .await
                            .map_err(|error| format!("recovered history projection failed: {error}"))?
                            .map_err(|error| error.message)?;
                        response_history = response;
                        prepared_initial_turns_page = page;
                        paged_usage = usage;
                    }
                    self.load_thread_from_resume_source_or_send_internal(
                        thread_id,
                        codex_thread.as_ref(),
                        &mut response_history,
                        rollout_path.as_deref(),
                        resume_source_thread,
                        include_turns,
                    ).await
                }.await;
                finish_phase(response_projection, PhaseOutcome::Loaded.for_result(&response_thread));
                let (mut thread, token_usage_snapshot) = match response_thread {
                    Ok(thread) => thread,
                    Err(message) => {
                        self.rollback_failed_resumed_thread(
                            thread_id,
                            &codex_thread,
                            was_already_running,
                        )
                        .await;
                        self.outgoing
                            .send_error(request_id, internal_error(message))
                            .await;
                        return Ok(());
                    }
                };
                thread.thread_source = codex_thread.config_snapshot().await.thread_source;

                set_thread_status_and_interrupt_stale_turns(
                    &mut thread,
                    ThreadStatus::Idle,
                    /*live_turn_id*/ None,
                );
                self.thread_watch_manager.upsert_thread(&thread).await;
                let config_snapshot = codex_thread.config_snapshot().await;
                let active_permission_profile = thread_response_active_permission_profile(
                    config_snapshot.active_permission_profile,
                );
                let permission_profile = config_snapshot.permission_profile.clone();
                let initial_turns_page = if let Some(mut page) = prepared_initial_turns_page {
                    normalize_thread_turns_status(&mut page.data, None);
                    Some(page)
                } else if let Some(params) = initial_turns_page.as_ref() {
                    // Page-only resumes are prepared with the integrity-checked
                    // snapshot. Full resumes can page their normalized turns.
                    match build_thread_resume_initial_turns_page(&thread.turns, params) {
                        Ok(page) => Some(page),
                        Err(error) => {
                            self.rollback_failed_resumed_thread(
                                thread_id,
                                &codex_thread,
                                was_already_running,
                            )
                            .await;
                            self.outgoing.send_error(request_id, error).await;
                            return Ok(());
                        }
                    }
                } else {
                    None
                };
                let thread_originator = config_snapshot.originator.clone();
                let response = ThreadResumeResponse {
                    thread,
                    model: session_configured.model,
                    model_provider: OPENAI_PROVIDER_ID.to_string(),
                    service_tier: session_configured.service_tier,
                    cwd: session_configured.cwd,
                    runtime_workspace_roots: config_snapshot.workspace_roots,
                    instruction_sources,
                    approval_policy: session_configured.approval_policy.into(),
                    approvals_reviewer: codex_app_server_protocol_types::ApprovalsReviewer::User,
                    sandbox: None,
                    permission_profile,
                    active_permission_profile,
                    reasoning_effort: session_configured.reasoning_effort,
                    initial_turns_page: initial_turns_page.map(omit_initial_turn_timing),
                };

                let connection_id = request_id.connection_id;
                if dynamic_tool_executor
                    && !self.outgoing.register_dynamic_tool_owner(thread_id, connection_id).await
                {
                    return Ok(());
                }
                // Setup is now committed. Keep the exact thread's delivery
                // ownership through the response, usage and idle finalization.
                let delivery = _thread_list_state_permit
                    .finish_with_delivery(&self.thread_list_state_permit, thread_id);
                let processor = self.clone();
                self.background_tasks
                    .spawn(async move {
                        let (_resume_identity, _delivery) = (_thread_list_state_permit, delivery);
                        processor
                            .outgoing
                            .send_response_with_thread_originator(
                                request_id,
                                response,
                                thread_originator,
                            )
                            .await;
                        if let Some(token_usage_snapshot) = token_usage_snapshot.or(paged_usage) {
                            // The client needs restored usage before it starts another turn.
                            // Sending after the response preserves JSON-RPC request ordering while
                            // still filling the status line before the next turn lifecycle begins.
                            send_thread_token_usage_update_to_connection(
                                &processor.outgoing,
                                connection_id,
                                thread_id,
                                token_usage_snapshot,
                            )
                            .await;
                        }
                        codex_thread.emit_thread_idle_lifecycle_if_idle().await;
                    })
                    .await
                    .map_err(|error| {
                        internal_error(format!("resume finalization failed: {error}"))
                    })?;
            }
            Err(err @ CodexErr::ResumeParentNotLoaded(parent_id)) => {
                let mut error = thread_invalid_request(
                    format!("error resuming thread: {err}"),
                    ThreadErrorReason::ParentNotLoaded,
                );
                if let Some(serde_json::Value::Object(data)) = error.data.as_mut() {
                    data.insert("parentThreadId".to_string(), serde_json::json!(parent_id));
                }
                return Err(error);
            }
            Err(err) => {
                let error = internal_error(format!("error resuming thread: {err}"));
                self.outgoing.send_error(request_id, error).await;
            }
        }
        return Ok(());
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResumeRestart {
    ConfigurationGenerationChanged,
    ParentRuntimeNowAvailable,
    StoredThreadRevalidationChanged,
    BorrowedRuntimeNotAvailable,
}

impl ResumeRestart {
    const fn as_str(self) -> &'static str {
        match self {
            Self::ConfigurationGenerationChanged => "configuration_generation_changed",
            Self::ParentRuntimeNowAvailable => "parent_runtime_now_available",
            Self::StoredThreadRevalidationChanged => "stored_thread_revalidation_changed",
            Self::BorrowedRuntimeNotAvailable => "borrowed_runtime_not_available",
        }
    }
}

fn record_resume_restart(operation: Option<&str>, reason: ResumeRestart) {
    if let Some(operation) = operation {
        let _ = codex_protocol::timing::observations::record(
            "thread_resume_restart", "", "", operation, serde_json::json!({ "reason": reason.as_str() }),
        );
    }
}
