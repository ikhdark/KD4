use super::ParsedThreadId;
use super::ThreadRequestProcessor;
use super::projection::thread_from_stored_thread;
use super::verify_prepared_thread_identity;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS;
use crate::request_processors::AgentStatus;
use crate::request_processors::Arc;
use crate::request_processors::AskForApproval;
use crate::request_processors::CodexThread;
use crate::request_processors::ConnectionRequestId;
use crate::request_processors::HashMap;
use crate::request_processors::IdleThreadShutdownResult;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::QueueOrigin;
use crate::request_processors::Result;
use crate::request_processors::ThreadConfigSnapshot;
use crate::request_processors::ThreadId;
use crate::request_processors::ThreadResumeParams;
use crate::request_processors::ThreadStatus;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use crate::request_processors::shutdown_idle_thread_for_resume;
use crate::request_processors::thread_access::set_app_server_client_info;
use crate::request_processors::warn;
use codex_core::missing_persisted_history;

fn collect_resume_override_mismatches(
    request: &ThreadResumeParams,
    config_snapshot: &ThreadConfigSnapshot,
) -> Vec<String> {
    let mut mismatch_details = Vec::new();

    if let Some(requested_model) = request.model.as_deref()
        && requested_model != config_snapshot.model
    {
        mismatch_details.push(format!(
            "model requested={requested_model} active={}",
            config_snapshot.model
        ));
    }
    if let Some(requested_service_tier) = request.service_tier.as_ref()
        && requested_service_tier != &config_snapshot.service_tier
    {
        mismatch_details.push(format!(
            "service_tier requested={requested_service_tier:?} active={:?}",
            config_snapshot.service_tier
        ));
    }
    if let Some(requested_cwd) = request.cwd.as_deref() {
        let requested_cwd_path = std::path::PathBuf::from(requested_cwd);
        if requested_cwd_path != config_snapshot.cwd().as_path() {
            mismatch_details.push(format!(
                "cwd requested={} active={}",
                requested_cwd_path.display(),
                config_snapshot.cwd().display()
            ));
        }
    }
    if let Some(requested_runtime_workspace_roots) = request.runtime_workspace_roots.as_ref() {
        let requested_runtime_workspace_roots = requested_runtime_workspace_roots.to_vec();
        if requested_runtime_workspace_roots != config_snapshot.workspace_roots {
            mismatch_details.push(format!(
                "runtime_workspace_roots requested={requested_runtime_workspace_roots:?} active={:?}",
                config_snapshot.workspace_roots
            ));
        }
    }
    // Another name has to be refused with its reason, which only loading does.
    if let Some(requested_permissions) = request.permissions.as_deref()
        && !(requested_permissions == BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS
            && config_snapshot
                .active_permission_profile
                .as_ref()
                .is_some_and(|active| active.id == requested_permissions))
    {
        mismatch_details.push(format!(
            "permissions override {requested_permissions:?} requires a cold resume; active={:?}",
            config_snapshot.active_permission_profile
        ));
    }
    if let Some(requested_personality) = request.personality.as_ref()
        && config_snapshot.personality.as_ref() != Some(requested_personality)
    {
        mismatch_details.push(format!(
            "personality requested={requested_personality:?} active={:?}",
            config_snapshot.personality
        ));
    }

    mismatch_details
}

fn collect_resume_ignored_overrides(
    request: &ThreadResumeParams,
    config_snapshot: &ThreadConfigSnapshot,
    base_instructions_match: bool,
    config_already_applied: bool,
) -> Vec<&'static str> {
    let mut ignored = Vec::new();
    // Desktop can resend approval defaults when attaching to a live
    // runtime. Only mismatches belong here: matching hints must not retire an idle cache.
    if let Some(requested_approval) = request.approval_policy.as_ref() {
        let active_approval: AskForApproval = config_snapshot.approval_policy.into();
        if requested_approval != &active_approval {
            ignored.push("approvalPolicy");
        }
    }
    if request
        .config
        .as_ref()
        .is_some_and(|config| !config.is_empty())
        && !config_already_applied
    {
        ignored.push("config");
    }
    if request.base_instructions.is_some() && !base_instructions_match {
        ignored.push("baseInstructions");
    }
    if request
        .developer_instructions
        .as_ref()
        .is_some_and(|requested| config_snapshot.developer_instructions.as_ref() != Some(requested))
    {
        ignored.push("developerInstructions");
    }
    ignored
}

/// Outcome of trying to satisfy a resume request from an already loaded thread.
pub(super) enum RunningThreadResumeResult {
    /// The request was delegated to the loaded thread.
    Handled,
    /// No loaded thread handled the request.
    NotRunning,
}

impl ThreadRequestProcessor {
    /// Whether a cold resume with these config overrides would load what is loaded already.
    async fn runs_with_config(
        &self,
        thread: &Arc<CodexThread>,
        thread_id: ThreadId,
        overrides: &HashMap<String, serde_json::Value>,
        settings: &ThreadConfigSnapshot,
    ) -> bool {
        let Some(state) = self.thread_state_manager.existing_thread_state(thread_id).await else {
            return false;
        };
        let Some(applied) = state.lock().await.applied_config_layers(thread, overrides, settings)
        else {
            return false;
        };
        // The files can have changed on disk without any event, so read them again.
        self.config_manager
            .load_for_cwd(
                Some(overrides.clone()),
                Default::default(),
                Some(settings.cwd.to_path_buf()),
            )
            .await
            .is_ok_and(|config| config.config_layer_stack == applied)
    }

    #[tracing::instrument(target = "codex_app_server_handlers::request_processors::thread_processor", level = "trace", skip_all)]
    pub(super) async fn resume_running_thread(
        &self,
        request_id: &ConnectionRequestId,
        params: &ThreadResumeParams,
        parsed_thread_id: &ParsedThreadId,
        queue_origin: QueueOrigin,
        prepared_thread_id: Option<ThreadId>,
    ) -> Result<RunningThreadResumeResult, JSONRPCErrorError> {
        let verify_path = |id: ThreadId, active: &std::path::Path| {
            if let Some(requested) = params.path.as_ref()
                && !self.resume_rollout_paths_match(requested, active)
            {
                return Err(invalid_request(format!(
                    "cannot resume running thread {id} with stale path: requested `{}`, active `{}`",
                    requested.display(), active.display()
                )));
            }
            Ok(())
        };
        let running_thread = if params.history.is_some() {
            if let Some(existing_thread_id) = parsed_thread_id.valid()
                && self
                    .thread_manager
                    .get_thread(existing_thread_id)
                    .await
                    .is_ok()
            {
                return Err(invalid_request(format!(
                    "cannot resume thread {existing_thread_id} with history while it is already running"
                )));
            }
            None
        } else if let Some(existing_thread_id) = parsed_thread_id.valid()
            && let Ok(existing_thread) = self.thread_manager.get_thread(existing_thread_id).await
        {
            // A rejected path must not cause a lazy writer to publish a file.
            if let Some(active) = existing_thread.rollout_path() {
                verify_path(existing_thread_id, &active)?;
            }
            let source_thread = self
                .read_stored_thread_for_resume(
                    parsed_thread_id,
                    /*path*/ None,
                    /*include_history*/ false,
                )
                .await?;
            Some((existing_thread_id, existing_thread, source_thread, None))
        } else {
            let source_thread = self
                .read_stored_thread_for_resume(
                    parsed_thread_id,
                    params.path.as_ref(),
                    /*include_history*/ false,
                )
                .await?;
            let existing_thread_id = source_thread.thread_id;
            match self.thread_manager.get_thread(existing_thread_id).await {
                Ok(existing_thread) => {
                    Some((existing_thread_id, existing_thread, source_thread, params.path.as_ref()))
                }
                Err(_) => {
                    // The running-thread probe deliberately avoids loading persisted history.
                    // A cold resume must go through the normal rollout read below, which reloads
                    // the same source with `include_history = true` before constructing
                    // `InitialHistory`.
                    return Ok(RunningThreadResumeResult::NotRunning);
                }
            }
        };

        if let Some((existing_thread_id, existing_thread, source_thread, history_path)) = running_thread {
            verify_prepared_thread_identity(prepared_thread_id, existing_thread_id)?;
            if !existing_thread.is_running() {
                // A stream may have failed while no listener was attached.
                // Reuse the listener's exact-instance retirement owner rather
                // than leaving an unhealthy loaded runtime permanently parked.
                let state = self.thread_state_manager.thread_state(existing_thread_id).await;
                self.ensure_listener_task_running(existing_thread_id, existing_thread.clone(), state).await?;
                return Err(invalid_request(format!(
                    "thread {existing_thread_id} is retiring; retry after shutdown completes"
                )));
            }
            let existing_thread_rollout_path = existing_thread.rollout_path();
            if (history_path.is_some() || existing_thread_rollout_path.is_none())
                && let Some(active) = existing_thread_rollout_path.as_ref().or(source_thread.rollout_path.as_ref())
            {
                verify_path(existing_thread_id, active)?;
            }
            let config_snapshot = existing_thread.config_snapshot().await;
            let mismatch_details = collect_resume_override_mismatches(params, &config_snapshot);
            let base_instructions_match = match params.base_instructions.as_deref() {
                Some(requested) => existing_thread.base_instructions_match(requested).await,
                None => false,
            };
            let config_already_applied = match params.config.as_ref() {
                Some(config) => self.runs_with_config(&existing_thread, existing_thread_id, config, &config_snapshot).await,
                None => false,
            };
            let ignored_overrides = collect_resume_ignored_overrides(
                params, &config_snapshot, base_instructions_match, config_already_applied,
            );
            if !mismatch_details.is_empty() || !ignored_overrides.is_empty() {
                let has_subscribers = !self
                    .thread_state_manager
                    .subscribed_connection_ids(existing_thread_id)
                    .await
                    .is_empty();
                let loaded_status = self
                    .thread_watch_manager
                    .loaded_status_for_thread(&existing_thread_id.to_string())
                    .await;
                let is_running =
                    matches!(existing_thread.agent_status().await, AgentStatus::Running);

                if !has_subscribers && matches!(loaded_status, ThreadStatus::Idle) && !is_running {
                    // A loaded idle thread is only a cache entry. Shut it down
                    // before removing it so cold resume cannot duplicate a
                    // thread that timed out during shutdown.
                    match shutdown_idle_thread_for_resume(
                        &self.thread_manager,
                        &self.outgoing,
                        &self.pending_thread_unloads,
                        &self.thread_state_manager,
                        &self.thread_watch_manager,
                        self.thread_queue_processor.as_ref(),
                        existing_thread_id,
                        Arc::clone(&existing_thread),
                    )
                    .await
                    {
                        IdleThreadShutdownResult::ReadyForColdResume => {
                            // Shutdown can flush newer rollout items, so reload the
                            // stored thread before starting the replacement session.
                            return Ok(RunningThreadResumeResult::NotRunning);
                        }
                        IdleThreadShutdownResult::Closing => {
                            return Err(crate::request_processors::thread_lifecycle::thread_closing_error(
                                existing_thread_id,
                            ));
                        }
                    }
                }

                if !mismatch_details.is_empty() {
                    return Err(invalid_request(format!(
                        "cannot apply thread/resume overrides to loaded thread {existing_thread_id}: {}",
                        mismatch_details.join("; ")
                    )));
                }
                // Desktop can resend approval hints, config and instructions
                // when attaching. These do not replace the live configuration.
                // Rejoin without mutating or interrupting the loaded session; cold
                // resume above still applies them when it is safe to replace it.
                warn!(target: "codex_app_server_handlers::request_processors::thread_processor",
                    thread_id = %existing_thread_id,
                    ignored_overrides = ?ignored_overrides,
                    "rejoining loaded thread without applying approval, config or instruction overrides"
                );
            }
            let thread_state = self
                .thread_state_manager
                .thread_state(existing_thread_id)
                .await;
            self.ensure_listener_task_running(
                existing_thread_id,
                existing_thread.clone(),
                thread_state.clone(),
            )
            .await?;
            set_app_server_client_info(
                existing_thread.as_ref(),
                queue_origin.client_name.clone(),
                queue_origin.client_version.clone(),
            )
            .await?;

            let (thread_summary, _) = thread_from_stored_thread(source_thread, &self.config.cwd);

            let (
                listener_command_tx,
                listener_cancellation,
                listener_generation,
                resume_history_is_seeded,
                history_generation,
            ) = {
                let thread_state = thread_state.lock().await;
                let route = if thread_state.listener_matches(&existing_thread) {
                    thread_state.listener_command_route()
                } else {
                    None
                };
                let Some((listener_command_tx, cancellation)) = route else {
                    return Err(internal_error(format!(
                        "failed to enqueue running thread resume for thread {existing_thread_id}: thread listener is not running"
                    )));
                };
                (
                    listener_command_tx,
                    cancellation,
                    thread_state.listener_generation,
                    thread_state.resume_history_is_seeded_for_current_listener(),
                    thread_state.turn_index_history_generation(),
                )
            };
            let include_turns = !params.exclude_turns;
            let history_items = if include_turns || !resume_history_is_seeded {
                let history_source = self
                    .read_stored_thread_for_resume(
                        parsed_thread_id,
                        history_path,
                        /*include_history*/ true,
                    )
                    .await?;
                verify_prepared_thread_identity(Some(existing_thread_id), history_source.thread_id)?;
                Some(
                    history_source
                        .history
                        .map(|history| history.items)
                        .ok_or_else(|| {
                            internal_error(missing_persisted_history(&existing_thread_id))
                        })?,
                )
            } else {
                None
            };

            let command = crate::thread_state::ThreadListenerCommand::SendThreadResumeResponse(
                Box::new(crate::thread_state::PendingThreadResumeRequest {
                    request_id: request_id.clone(),
                    history_items,
                    history_generation,
                    listener_generation,
                    dynamic_tool_executor: params.dynamic_tool_executor,
                    thread_summary,
                    on_subscribed: {
                        let queue = self.thread_queue_processor.clone();
                        Box::new(move || {
                            if let Some(queue) = queue {
                                queue.adopt_orphans(existing_thread_id, queue_origin);
                            }
                        })
                    },
                    include_turns,
                    initial_turns_page: params.initial_turns_page.clone(),
                }),
            );
            let admitted = tokio::select! {
                biased;
                _ = listener_cancellation.cancelled() => false,
                result = listener_command_tx.send(command) => result.is_ok(),
            };
            if !admitted {
                return Err(internal_error(format!(
                    "failed to enqueue running thread resume for thread {existing_thread_id}: thread listener command channel is closed"
                )));
            }
            // The listener owns the terminal outcome from here, including if
            // retirement wins before the queued command can be dequeued.
            return Ok(RunningThreadResumeResult::Handled);
        }
        Ok(RunningThreadResumeResult::NotRunning)
    }
}
