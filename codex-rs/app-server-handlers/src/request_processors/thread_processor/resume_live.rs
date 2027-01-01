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
use crate::request_processors::Path;
use crate::request_processors::QueueOrigin;
use crate::request_processors::Result;
use crate::request_processors::ThreadConfigSnapshot;
use crate::request_processors::ThreadId;
use crate::request_processors::ThreadResumeParams;
use crate::request_processors::ThreadStatus;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use crate::request_processors::oneshot;
use crate::request_processors::shutdown_idle_thread_for_resume;
use crate::request_processors::thread_access::set_app_server_client_info;
use crate::request_processors::thread_lifecycle::is_thread_closing;
use crate::request_processors::warn;
use codex_core::missing_persisted_history;

/// A permission profile is a safety choice, so it is never joined silently. Any name but the
/// active full-access one has to be refused with its reason, which only loading does.
fn refused_permissions(
    request: &ThreadResumeParams,
    config_snapshot: &ThreadConfigSnapshot,
) -> Option<String> {
    let requested = request.permissions.as_deref()?;
    let active = config_snapshot.active_permission_profile.as_ref();
    if requested == BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS
        && active.is_some_and(|active| active.id == requested)
    {
        return None;
    }
    Some(format!(
        "permissions override {requested:?} requires a cold resume; active={active:?}"
    ))
}

fn collect_resume_ignored_overrides(
    request: &ThreadResumeParams,
    config_snapshot: &ThreadConfigSnapshot,
    base_instructions_match: bool,
    config_already_applied: bool,
) -> Vec<&'static str> {
    let mut ignored = Vec::new();
    // The answer names the live values of these, so the client shows what really runs.
    if request.model.as_ref().is_some_and(|model| *model != config_snapshot.model) {
        ignored.push("model");
    }
    if request.service_tier.as_ref().is_some_and(|tier| *tier != config_snapshot.service_tier) {
        ignored.push("serviceTier");
    }
    if request.cwd.as_deref().is_some_and(|cwd| Path::new(cwd) != config_snapshot.cwd().as_path()) {
        ignored.push("cwd");
    }
    if request
        .runtime_workspace_roots
        .as_ref()
        .is_some_and(|roots| *roots != config_snapshot.workspace_roots)
    {
        ignored.push("runtimeWorkspaceRoots");
    }
    if request.personality.is_some() && request.personality != config_snapshot.personality {
        ignored.push("personality");
    }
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
    /// The loaded thread's listener answers, or hands the request back.
    Queued(ThreadId, oneshot::Receiver<()>),
    /// No loaded thread handled the request.
    NotRunning,
    /// The loaded thread is going away. Its stored history can be resumed after that.
    Retiring(ThreadId),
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
        let (existing_thread_id, existing_thread, source_thread, history_path) = if let Some(existing_thread_id) = parsed_thread_id.valid()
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
            (existing_thread_id, existing_thread, source_thread, None)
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
                    (existing_thread_id, existing_thread, source_thread, params.path.as_ref())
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

        verify_prepared_thread_identity(prepared_thread_id, existing_thread_id)?;
        if !existing_thread.is_running() {
            // A stream may have failed while no listener was attached.
            // Reuse the listener's exact-instance retirement owner rather
            // than leaving an unhealthy loaded runtime permanently parked.
            let state = self.thread_state_manager.thread_state(existing_thread_id).await;
            match self.ensure_listener_task_running(existing_thread_id, existing_thread.clone(), state).await {
                Err(error) if !is_thread_closing(&error) => return Err(error),
                _ => return Ok(RunningThreadResumeResult::Retiring(existing_thread_id)),
            }
        }
        let existing_thread_rollout_path = existing_thread.rollout_path();
        if (history_path.is_some() || existing_thread_rollout_path.is_none())
            && let Some(active) = existing_thread_rollout_path.as_ref().or(source_thread.rollout_path.as_ref())
        {
            verify_path(existing_thread_id, active)?;
        }
        let config_snapshot = existing_thread.config_snapshot().await;
        let refused_permissions = refused_permissions(params, &config_snapshot);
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
        if refused_permissions.is_some() || !ignored_overrides.is_empty() {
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
                        return Ok(RunningThreadResumeResult::Retiring(existing_thread_id));
                    }
                }
            }

            if let Some(refused) = refused_permissions {
                return Err(invalid_request(format!(
                    "cannot apply thread/resume overrides to loaded thread {existing_thread_id}: {refused}"
                )));
            }
            // Desktop can resend its own settings, config and instructions
            // when attaching. These do not replace the live configuration.
            // Rejoin without mutating or interrupting the loaded session; cold
            // resume above still applies them when it is safe to replace it.
            warn!(target: "codex_app_server_handlers::request_processors::thread_processor",
                thread_id = %existing_thread_id,
                ignored_overrides = ?ignored_overrides,
                "rejoining loaded thread without applying its overrides"
            );
        }
        let thread_state = self
            .thread_state_manager
            .thread_state(existing_thread_id)
            .await;
        match self
            .ensure_listener_task_running(
                existing_thread_id,
                existing_thread.clone(),
                thread_state.clone(),
            )
            .await
        {
            Err(error) if is_thread_closing(&error) => {
                return Ok(RunningThreadResumeResult::Retiring(existing_thread_id));
            }
            result => result?,
        }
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
                return Ok(RunningThreadResumeResult::Retiring(existing_thread_id));
            };
            (
                listener_command_tx,
                cancellation,
                thread_state.listener_generation,
                thread_state.resume_history_is_seeded_for_current_listener(),
                thread_state.turn_index_history_generation(),
            )
        };
        let include_turns = !params.excludes_turns();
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

        let (hand_back, handed_back) = oneshot::channel();
        let command = crate::thread_state::ThreadListenerCommand::SendThreadResumeResponse(
            Box::new(crate::thread_state::PendingThreadResumeRequest {
                request_id: request_id.clone(),
                hand_back,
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
            return Ok(RunningThreadResumeResult::Retiring(existing_thread_id));
        }
        // The listener owns the terminal outcome from here, unless
        // retirement wins before it can take the queued command.
        Ok(RunningThreadResumeResult::Queued(existing_thread_id, handed_back))
    }
}
