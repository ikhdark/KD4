use crate::request_processors::outcome::{PhaseOutcome, finish_phase};
use super::ParsedThreadId;
use super::ThreadRequestProcessor;
use super::persisted_settings::ReconstructedConfig;
use super::persisted_settings::persisted_settings_fallback;
use super::request_phase_observation;
use super::resume_live::RunningThreadResumeResult;
use super::resume_publication::ResumedThread;
use super::resume_source::parent_not_loaded_error;
use super::resume_source::resume_failed;
use super::resume_source::resume_parent_dependency;
use super::resume_view::ResumeView;
use super::verify_prepared_thread_identity;
use codex_protocol::persisted_thread_settings::reduce_persisted_thread_settings;
use crate::request_processors::AbsolutePathBuf;
use crate::request_processors::Arc;
use crate::request_processors::CodexErr;
use crate::request_processors::CodexThread;
use crate::request_processors::ConnectionRequestId;
use crate::request_processors::Duration;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::NewThread;
use crate::request_processors::QueueOrigin;
use crate::request_processors::Result;
use crate::request_processors::ThreadId;
use crate::request_processors::ThreadResumeParams;
use crate::request_processors::config_errors::ConfigLoadResultExt;
use crate::request_processors::internal_error;
use crate::request_processors::invalid_request;
use crate::request_processors::is_config_generation_changed;
use crate::request_processors::oneshot;
use crate::request_processors::resolve_runtime_workspace_roots;
use crate::request_processors::thread_lifecycle::thread_closing_error;
use crate::request_processors::warn;

const MAX_THREAD_RESUME_CONFIG_ATTEMPTS: usize = 3;
/// How long a resume waits for the same thread to finish closing.
const CLOSING_THREAD_LIMIT: Duration = Duration::from_secs(60);

impl ThreadRequestProcessor {
    pub(super) async fn rollback_failed_resumed_thread(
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
        match self
            .listener_task_context()
            .finalize_failed_thread_setup(thread_id, rollback_succeeded)
            .await
        {
            None => {}
            Some(current) if Arc::ptr_eq(&current, thread) => {
                warn!(target: "codex_app_server_handlers::request_processors::thread_processor", "skipping app-server cleanup for failed resume {thread_id}: retirement is unconfirmed");
            }
            Some(_) => {
                warn!(target: "codex_app_server_handlers::request_processors::thread_processor",
                    "skipping app-server cleanup for failed resume {thread_id}: a different thread instance is loaded under that id"
                );
            }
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
        let mut closing_id =
            prepared_thread_id.or_else(|| ParsedThreadId::parse(&params.thread_id).valid());
        // A disconnect does not cancel this request, so the wait needs its own limit.
        let closing_deadline = tokio::time::Instant::now() + CLOSING_THREAD_LIMIT;
        let mut retirement_pause = Duration::from_millis(50);
        loop {
            // The unload needs the permits of an attempt, so wait for it in between.
            if let Some(thread_id) = closing_id
                && tokio::time::timeout_at(
                    closing_deadline,
                    self.pending_thread_unloads.wait_until_finished(&thread_id),
                )
                .await
                .is_err()
            {
                return Err(thread_closing_error(thread_id));
            }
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
            let retiring_id = match result {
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
                    continue;
                }
                Err(error) if !retried_after_parent => {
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
                    continue;
                }
                Err(error) => return Err(error),
                Ok(ResumeAttempt::Settled) => return Ok(()),
                Ok(ResumeAttempt::Retiring(thread_id)) => thread_id,
                // The attempt has released its permits, so the listener can finish.
                Ok(ResumeAttempt::Queued(thread_id, handed_back)) => match handed_back.await {
                    Ok(()) => thread_id,
                    Err(_) => return Ok(()),
                },
            };
            if tokio::time::Instant::now() + retirement_pause >= closing_deadline {
                return Err(thread_closing_error(retiring_id));
            }
            record_resume_restart(diagnostic_operation, ResumeRestart::RuntimeRetiring);
            closing_id = Some(retiring_id);
            // The retirement can still be about to mark the unload.
            tokio::time::sleep(retirement_pause).await;
            retirement_pause = (retirement_pause * 2).min(Duration::from_secs(1));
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
    ) -> Result<ResumeAttempt, JSONRPCErrorError> {
        let queue_origin = QueueOrigin {
            request_id: request_id.clone(),
            client_name: app_server_client_name,
            client_version: app_server_client_version,
            supports_openai_form_elicitation,
        };
        let mut revalidation_restarts = 0;
        'resume: loop {
        let parsed_thread_id = ParsedThreadId::parse(&params.thread_id);
        if let Some(thread_id) = parsed_thread_id.valid()
            && self.pending_thread_unloads.contains(&thread_id).await
        {
            return Ok(ResumeAttempt::Retiring(thread_id));
        }

        // Use the outer queue's identity for the inner resume admission.
        // Preserve the existing path validation even if a loaded explicit ID
        // takes precedence; each subsequent read still verifies its own source.
        if params.path.is_some() {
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
                queue_origin.clone(),
                prepared_thread_id,
            )
            .await;
        finish_phase(live_probe, PhaseOutcome::Returned.for_result(&live_result));
        match live_result {
            Ok(RunningThreadResumeResult::Queued(thread_id, handed_back)) => {
                return Ok(ResumeAttempt::Queued(thread_id, handed_back));
            }
            Ok(RunningThreadResumeResult::Retiring(thread_id)) => {
                return Ok(ResumeAttempt::Retiring(thread_id));
            }
            Ok(RunningThreadResumeResult::NotRunning) => {}
            Err(error) => {
                self.outgoing.send_error(request_id, error).await;
                return Ok(ResumeAttempt::Settled);
            }
        };

        // Cold history/config work is per-thread. Keep only its identity gate;
        // mutations can proceed, then the metadata fence below revalidates it.
        _thread_list_state_permit.release_state();
        // Core may borrow a runtime loaded while cold history/config were awaited.
        let running_resume_params = params.clone();
        let include_turns = !params.excludes_turns();
        let ThreadResumeParams {
            thread_id: _,
            dynamic_tool_executor,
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
            exclude_turns: _,
            initial_turns_page,
        } = params;
        let applied_overrides = request_overrides.clone();

        let history_load = request_phase_observation(diagnostic_operation, "thread_resume_history_load");
        let resume_result = self
            .resume_thread_from_rollout(&parsed_thread_id, path.as_ref())
            .await
            .and_then(|(thread_history, stored_thread)| {
                verify_prepared_thread_identity(prepared_thread_id, stored_thread.thread_id)?;
                Ok((thread_history, stored_thread))
            });
        finish_phase(history_load, PhaseOutcome::Loaded.for_result(&resume_result));
        let (thread_history, source) = match resume_result {
            Ok(value) => value,
            Err(error) => {
                self.outgoing.send_error(request_id, error).await;
                return Ok(ResumeAttempt::Settled);
            }
        };

        let persisted_fallback = persisted_settings_fallback(&source);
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
        let typesafe_overrides = self.build_thread_config_overrides(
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
        let ReconstructedConfig {
            config,
            policy_generation,
            explicit_overrides,
        } = self
            .load_reconstructed_config(
                request_overrides,
                typesafe_overrides,
                &reduced_settings,
                history_cwd,
                diagnostic_operation,
            )
            .await?;

        let applied_config = applied_overrides
            .map(|overrides| (overrides, Arc::clone(&config.config_layer_stack)));

        let response_history_build = request_phase_observation(diagnostic_operation, "thread_resume_history_projection");
        let (thread_history, view) =
            match ResumeView::prepare(thread_history, include_turns, initial_turns_page).await {
                Ok(prepared) => prepared,
                Err(error) => {
                    self.outgoing.send_error(request_id, error).await;
                    return Ok(ResumeAttempt::Settled);
                }
            };
        finish_phase(response_history_build, PhaseOutcome::Prepared);
        let advisory_fence = request_phase_observation(diagnostic_operation, "thread_resume_state_reacquire");
        _thread_list_state_permit.reacquire_state().await;
        finish_phase(advisory_fence, PhaseOutcome::Acquired);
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
            params = running_resume_params;
            revalidation_restarts += 1;
            if revalidation_restarts >= 3 {
                let mut error = invalid_request("thread changed repeatedly during resume; retry the request");
                error.data = Some(serde_json::json!({"reason": "threadChanged"}));
                return Err(error);
            }
            record_resume_restart(diagnostic_operation, ResumeRestart::StoredThreadRevalidationChanged);
            continue 'resume;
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
        if let Err(error) = &activation_result
            && codex_core::is_resumed_history_changed(error)
            && revalidation_restarts < 2
            && let Some(retry_params) = running_resume_params.clone()
        {
            // Settings and pages came from the older read, so all of it is read again.
            record_resume_restart(diagnostic_operation, ResumeRestart::HistoryChangedWhileOpening);
            revalidation_restarts += 1;
            params = retry_params;
            continue 'resume;
        }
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
                    return match self.resume_running_thread(
                        &request_id,
                        &running_resume_params,
                        &parsed_thread_id,
                        queue_origin.clone(),
                        prepared_thread_id,
                    ).await {
                        Ok(RunningThreadResumeResult::Queued(thread_id, handed_back)) => {
                            Ok(ResumeAttempt::Queued(thread_id, handed_back))
                        }
                        Ok(RunningThreadResumeResult::Retiring(thread_id)) => {
                            Ok(ResumeAttempt::Retiring(thread_id))
                        }
                        Ok(RunningThreadResumeResult::NotRunning) => {
                            // The live owner may have retired an idle cache for
                            // overrides. Restart cold preparation with fresh history;
                            // leaving this iteration releases its list-state permit.
                            record_resume_restart(diagnostic_operation, ResumeRestart::BorrowedRuntimeNotAvailable);
                            params = running_resume_params;
                            continue 'resume;
                        }
                        Err(error) => {
                            self.outgoing.send_error(request_id, error).await;
                            Ok(ResumeAttempt::Settled)
                        }
                    };
                }
                self.publish_resumed_thread(ResumedThread {
                    request_id,
                    thread_id,
                    codex_thread,
                    session_configured,
                    resume_source_thread: current,
                    view,
                    applied_config,
                    queue_origin,
                    dynamic_tool_executor,
                    thread_list_state_permit: _thread_list_state_permit,
                    diagnostic_operation,
                })
                .await?;
            }
            Err(err @ CodexErr::ResumeParentNotLoaded(parent_id)) => {
                return Err(parent_not_loaded_error(&err, parent_id));
            }
            Err(err) => {
                let error = internal_error(resume_failed(&err));
                self.outgoing.send_error(request_id, error).await;
            }
        }
        return Ok(ResumeAttempt::Settled);
        }
    }
}

enum ResumeAttempt {
    /// The client has its answer.
    Settled,
    /// The loaded thread's listener answers, or hands the request back.
    Queued(ThreadId, oneshot::Receiver<()>),
    /// The loaded thread is going away; nothing was sent to the client.
    Retiring(ThreadId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResumeRestart {
    ConfigurationGenerationChanged,
    ParentRuntimeNowAvailable,
    StoredThreadRevalidationChanged,
    BorrowedRuntimeNotAvailable,
    RuntimeRetiring,
    HistoryChangedWhileOpening,
}

impl ResumeRestart {
    const fn as_str(self) -> &'static str {
        match self {
            Self::ConfigurationGenerationChanged => "configuration_generation_changed",
            Self::ParentRuntimeNowAvailable => "parent_runtime_now_available",
            Self::StoredThreadRevalidationChanged => "stored_thread_revalidation_changed",
            Self::BorrowedRuntimeNotAvailable => "borrowed_runtime_not_available",
            Self::RuntimeRetiring => "runtime_retiring",
            Self::HistoryChangedWhileOpening => "history_changed_while_opening",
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
