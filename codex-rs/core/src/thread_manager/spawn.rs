use super::*;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::session::CodexSpawnArgs;
use crate::session::CodexSpawnOk;
use crate::session::INITIAL_SUBMIT_ID;
use crate::session::session::SessionSettingsUpdate;
use codex_protocol::protocol::Event;

impl ThreadManagerState {
    /// Start a new agent thread without conversational history.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn spawn_new_thread_with_source(
        &self,
        config: Config,
        agent_control: AgentControl,
        session_source: SessionSource,
        parent_thread_id: Option<ThreadId>,
        thread_source: Option<ThreadSource>,
        metrics_service_name: Option<String>,
        inherited_environments: Option<TurnEnvironmentSnapshot>,
        inherited_exec_policy: Option<Arc<crate::exec_policy::ExecPolicyManager>>,
        thread_extension_init: ExtensionDataInit,
    ) -> CodexResult<NewThread> {
        Box::pin(self.spawn_thread_with_source(
            config,
            InitialHistory::New,
            DiagnosticOrigins::new(),
            Arc::clone(&self.auth_manager),
            agent_control,
            session_source,
            parent_thread_id,
            /*forked_from_thread_id*/ None,
            thread_source,
            Vec::new(),
            metrics_service_name,
            inherited_environments,
            inherited_exec_policy,
            /*parent_trace*/ None,
            thread_extension_init,
            /*supports_openai_form_elicitation*/ false,
            /*resume_setup*/ None,
        ))
        .await
    }

    pub(super) async fn restore_reconstructed_runtime_settings(
        &self,
        new_thread: &NewThread,
        settings: &PersistedThreadSettings,
        persist_snapshot: bool,
    ) -> CodexResult<()> {
        if settings.windows_sandbox_level.is_some() {
            new_thread
                .thread
                .codex
                .session
                .update_settings(SessionSettingsUpdate {
                    windows_sandbox_level: settings.windows_sandbox_level,
                    ..Default::default()
                })
                .await
                .map_err(invalid_reconstructed_setting)?;
        }
        if persist_snapshot {
            new_thread
                .thread
                .codex
                .session
                .persist_thread_settings_snapshot()
                .await?;
        }
        Ok(())
    }

    pub(crate) async fn resume_thread_with_history_with_source(
        self: &Arc<Self>,
        options: ResumeThreadWithHistoryOptions,
    ) -> CodexResult<NewThread> {
        let owner = Arc::clone(self);
        tokio::spawn(async move { owner.resume_child_owned(options).await })
            .await
            .map_err(|error| CodexErr::Fatal(format!("child resume owner failed: {error}")))?
    }

    async fn resume_child_owned(
        &self,
        options: ResumeThreadWithHistoryOptions,
    ) -> CodexResult<NewThread> {
        let ResumeThreadWithHistoryOptions {
            config,
            initial_history,
            agent_control,
            session_source,
            parent_thread_id,
        } = options;
        let resume_entry = match &initial_history {
            InitialHistory::Resumed(resumed) => Some(self.resume_leases.entry(resumed.conversation_id)),
            _ => None,
        };
        let _resume_guard = match resume_entry.as_ref() {
            Some(entry) => Some(entry.lock.lock().await),
            None => None,
        };
        // Restore the child's persisted identity and settings, not the sender's.
        let persisted = resolve_persisted_thread_settings(
            &initial_history,
            &mut ThreadSettingsReconstruction::default(),
        );
        let config = apply_reconstructed_settings_to_config_async(config, &persisted).await?;
        if !tokio::fs::metadata(config.cwd.as_path())
            .await
            .map(|m| m.is_dir())
            .unwrap_or(false)
        {
            return Err(CodexErr::InvalidRequest(format!(
                "child workspace is unavailable: {}",
                config.cwd.display(),
            )));
        }
        let thread_source = initial_history.get_resumed_thread_source();
        Box::pin(self.spawn_thread_with_source(
            config,
            initial_history,
            DiagnosticOrigins::new(),
            Arc::clone(&self.auth_manager),
            agent_control,
            session_source,
            parent_thread_id,
            /*forked_from_thread_id*/ None,
            thread_source,
            Vec::new(),
            /*metrics_service_name*/ None,
            /*inherited_environments*/ None,
            /*inherited_exec_policy*/ None,
            /*parent_trace*/ None,
            /*thread_extension_init*/ ExtensionDataInit::default(),
            /*supports_openai_form_elicitation*/ false,
            Some(ResumedRuntimeSetup {
                settings: persisted,
                recover_descendants: false,
            }),
        ))
        .await
    }

    /// Spawn a new thread with optional history and register it with the manager.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn spawn_thread(
        &self,
        config: Config,
        initial_history: InitialHistory,
        fork_origins: DiagnosticOrigins,
        auth_manager: Arc<AuthManager>,
        agent_control: AgentControl,
        parent_thread_id: Option<ThreadId>,
        forked_from_thread_id: Option<ThreadId>,
        thread_source: Option<ThreadSource>,
        dynamic_tools: Vec<codex_protocol::dynamic_tools::DynamicToolSpec>,
        metrics_service_name: Option<String>,
        parent_trace: Option<W3cTraceContext>,
        thread_extension_init: ExtensionDataInit,
        supports_openai_form_elicitation: bool,
    ) -> CodexResult<NewThread> {
        Box::pin(self.spawn_thread_with_source(
            config,
            initial_history,
            fork_origins,
            auth_manager,
            agent_control,
            self.session_source.clone(),
            parent_thread_id,
            forked_from_thread_id,
            thread_source,
            dynamic_tools,
            metrics_service_name,
            /*inherited_environments*/ None,
            /*inherited_exec_policy*/ None,
            parent_trace,
            thread_extension_init,
            supports_openai_form_elicitation,
            /*resume_setup*/ None,
        ))
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn spawn_thread_with_source(
        &self,
        config: Config,
        initial_history: InitialHistory,
        fork_origins: DiagnosticOrigins,
        auth_manager: Arc<AuthManager>,
        mut agent_control: AgentControl,
        mut session_source: SessionSource,
        mut parent_thread_id: Option<ThreadId>,
        forked_from_thread_id: Option<ThreadId>,
        thread_source: Option<ThreadSource>,
        dynamic_tools: Vec<codex_protocol::dynamic_tools::DynamicToolSpec>,
        metrics_service_name: Option<String>,
        inherited_environments: Option<TurnEnvironmentSnapshot>,
        inherited_exec_policy: Option<Arc<crate::exec_policy::ExecPolicyManager>>,
        parent_trace: Option<W3cTraceContext>,
        thread_extension_init: ExtensionDataInit,
        supports_openai_form_elicitation: bool,
        resume_setup: Option<ResumedRuntimeSetup>,
    ) -> CodexResult<NewThread> {
        // Session metadata predates the cwd-typed settings records. Empty metadata
        // is absence, but a supplied non-native cwd must not select the host default.
        if let Some(cwd) = initial_history.get_rollout_items().iter().find_map(|item| match item {
            RolloutItem::SessionMeta(meta) => Some(&meta.meta.cwd),
            _ => None,
        }) && !cwd.as_os_str().is_empty() && !cwd.is_absolute() {
            return Err(CodexErr::InvalidRequest(format!(
                "thread history cwd is not an absolute native path: {}",
                cwd.display(),
            )));
        }
        let is_resumed_thread = matches!(&initial_history, InitialHistory::Resumed(_));
        let rollback_persistence_on_finalize_error = !is_resumed_thread;
        if let InitialHistory::Resumed(resumed) = &initial_history {
            let thread_registry_lease = self
                .acquire_thread_registry_lease(resumed.conversation_id)
                .await;
            let stopped_thread = {
                let threads = self.write_thread_map().await;
                let thread = threads.get(&resumed.conversation_id).cloned();
                match thread {
                    Some(thread) if thread.is_running() => {
                        if let Some(requested_rollout_path) = resumed.rollout_path.as_deref()
                            && thread.rollout_path().as_deref() != Some(requested_rollout_path)
                        {
                            return Err(CodexErr::InvalidRequest(format!(
                                "thread {} is already running with a different rollout path",
                                resumed.conversation_id
                            )));
                        }
                        return Ok(NewThread {
                            thread_id: resumed.conversation_id,
                            session_configured: thread.session_configured(),
                            thread,
                            was_already_running: true,
                        });
                    }
                    thread => thread,
                }
            };
            if let Some(thread) = stopped_thread {
                // A closed event stream is not proof that accepted effects or
                // durable writers have stopped. Retain registration while the
                // exact instance drains; never wait with the global map locked.
                let retirement = thread.retire_stopped_generation().await?;
                self.detach_stopped_thread_if_same(
                    &thread_registry_lease,
                    &thread,
                    &retirement,
                    || {},
                )
                .await?;
                let late_reason = match retirement {
                    StoppedThreadRetirement::Orderly => None,
                    StoppedThreadRetirement::ConfirmedAfterDeadline => Some("a shutdown deadline"),
                    StoppedThreadRetirement::ConfirmedAfterLoopFailure(_) => Some("a session loop failure"),
                };
                if let Some(reason) = late_reason {
                    // This caller reconstructed history and settings before the
                    // drain. Retry with a fresh read instead of replaying it.
                    return Err(CodexErr::InvalidRequest(format!(
                        "stopped thread {} retired after {reason}; retry resume to reload persisted history",
                        resumed.conversation_id,
                    )));
                }
            }
        }
        if parent_thread_id.is_none()
            && let InitialHistory::Resumed(resumed) = &initial_history
            && let Ok(stored) = self
                .read_stored_thread(codex_thread_store::ReadThreadParams {
                    thread_id: resumed.conversation_id,
                    include_archived: true,
                    include_history: false,
                })
                .await
        {
            if let Some(current_parent) = stored.parent_thread_id {
                parent_thread_id = Some(current_parent);
                if let SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                    parent_thread_id, ..
                }) = &mut session_source
                {
                    *parent_thread_id = current_parent;
                }
            }
            // A legacy child header decodes a missing session ID as its own
            // thread ID. A directly resumed child has no root-bound controller
            // to supply the fallback that the root-mediated loader uses.
            if matches!(
                session_source,
                SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. })
            ) && !resumed.history.iter().find_map(|item| match item {
                RolloutItem::SessionMeta(line) => Some(line.meta.session_id),
                _ => None,
            }).is_some_and(|id| id != SessionId::from(resumed.conversation_id))
                && let Some(session_id) = self.legacy_worker_session_id(stored).await
            {
                agent_control.restore_session_id(session_id);
            }
        }
        let user_instructions = self
            .user_instructions_for_spawn(&initial_history, &session_source, parent_thread_id, forked_from_thread_id)
            .await?;
        let tracked_session_source = session_source.clone();
        let originator = self
            .effective_originator(
                &initial_history,
                metrics_service_name.as_deref(),
                &session_source,
                parent_thread_id,
                forked_from_thread_id,
            )
            .await;
        // Explicit resume auth may differ from the manager's startup auth.
        // Resolve model metadata with the same account as inference.
        let models_manager = if Arc::ptr_eq(&auth_manager, &self.auth_manager) {
            Arc::clone(&self.models_manager)
        } else {
            build_models_manager(&config, Arc::clone(&auth_manager))
        };
        let CodexSpawnOk {
            codex, thread_id, ..
        } = Box::pin(Codex::spawn_with_fork_origins(CodexSpawnArgs {
            config,
            user_instructions,
            installation_id: self.installation_id.clone(),
            auth_manager,
            models_manager,
            environment_manager: Arc::clone(&self.environment_manager),
            skills_service: Arc::clone(&self.skills_service),
            plugins_manager: Arc::clone(&self.plugins_manager),
            mcp_manager: Arc::clone(&self.mcp_manager),
            code_mode_session_provider: Arc::clone(&self.code_mode_session_provider),
            extensions: Arc::clone(&self.extensions),
            conversation_history: initial_history,
            session_source,
            forked_from_thread_id,
            parent_thread_id,
            thread_source,
            originator,
            agent_control,
            dynamic_tools,
            metrics_service_name,
            inherited_environments,
            inherited_exec_policy,
            parent_trace,
            thread_extension_init,
            supports_openai_form_elicitation,
            analytics_events_client: self.analytics_events_client.clone(),
            thread_store: Arc::clone(&self.thread_store),
            attestation_provider: self.attestation_provider.clone(),
        }, fork_origins))
        .await?;
        let new_thread = self
            .finalize_thread_spawn(
                codex,
                thread_id,
                tracked_session_source,
                rollback_persistence_on_finalize_error,
                resume_setup,
            )
            .await?;
        if is_resumed_thread {
            new_thread.thread.emit_thread_resume_lifecycle().await;
        }
        Ok(new_thread)
    }

    async fn finalize_thread_spawn(
        &self,
        codex: Codex,
        thread_id: ThreadId,
        session_source: SessionSource,
        rollback_persistence_on_error: bool,
        resume_setup: Option<ResumedRuntimeSetup>,
    ) -> CodexResult<NewThread> {
        let event = match codex.next_event().await {
            Ok(event) => event,
            Err(err) => {
                if let Err(shutdown_err) = codex.shutdown_and_wait_for_terminals().await {
                    warn!(target: "codex_core::thread_manager", "failed to shut down unregistered thread {thread_id}: {shutdown_err}");
                }
                if rollback_persistence_on_error {
                    rollback_created_thread_persistence(&self.thread_store, thread_id).await;
                }
                return Err(err);
            }
        };
        let session_configured = match event {
            Event {
                id,
                msg: EventMsg::SessionConfigured(session_configured),
            } if id == INITIAL_SUBMIT_ID => session_configured,
            _ => {
                if let Err(err) = codex.shutdown_and_wait_for_terminals().await {
                    warn!(target: "codex_core::thread_manager", "failed to shut down unregistered thread {thread_id}: {err}");
                }
                if rollback_persistence_on_error {
                    rollback_created_thread_persistence(&self.thread_store, thread_id).await;
                }
                return Err(CodexErr::SessionConfiguredNotFirstEvent);
            }
        };

        let thread = Arc::new(CodexThread::new(
            codex,
            session_configured.clone(),
            session_configured.rollout_path.clone(),
            session_source,
        ));
        let new_thread = NewThread {
            thread_id,
            thread: Arc::clone(&thread),
            session_configured,
            was_already_running: false,
        };
        if let Some(setup) = resume_setup {
            let restored = async {
                // Historical resume is runtime-only until the first turn.
                self.restore_reconstructed_runtime_settings(
                    &new_thread, &setup.settings, false,
                ).await?;
                if setup.recover_descendants
                    && !thread.session_source.is_non_root_agent()
                    && thread.session_source.parent_thread_id().is_none()
                {
                    let control = &thread.codex.session.services.agent_control;
                    control.register_session_root(thread_id, None);
                    control.restore_cold_descendants(thread_id).await?;
                }
                Ok::<_, CodexErr>(())
            }.await;
            if let Err(error) = restored {
                if let Err(shutdown_error) = thread.codex.shutdown_and_wait_for_terminals().await {
                    warn!(target: "codex_core::thread_manager", %thread_id, %shutdown_error, "failed to shut down unpublished resumed thread");
                }
                return Err(error);
            }
        }

        let removal_blocked;
        let agent_close_blocked;
        {
            let _thread_registry_lease = self.acquire_thread_registry_lease(thread_id).await;
            let mut threads = self.write_thread_map().await;
            {
                let removing = self.removing_threads.lock().unwrap_or_else(PoisonError::into_inner);
                removal_blocked = removing.contains_key(&thread_id)
                    || thread.session_source.parent_thread_id().is_some_and(|parent| removing.contains_key(&parent));
            }
            agent_close_blocked = thread.codex.session.services.agent_control.registry()
                .is_closing_agent_or_parent(thread_id, thread.session_source.parent_thread_id());
            if !removal_blocked && !agent_close_blocked
                && let std::collections::hash_map::Entry::Vacant(e) = threads.entry(thread_id)
            {
                thread
                    .codex
                    .session
                    .services
                    .agent_control
                    .remember_input_queue(
                        thread_id,
                        Arc::clone(&thread.codex.session.input_queue),
                    );
                e.insert(Arc::clone(&thread));
                return Ok(new_thread);
            }
        }

        if let Err(err) = thread.codex.shutdown_and_wait_for_terminals().await {
            warn!(target: "codex_core::thread_manager", "failed to shut down duplicate thread {thread_id}: {err}");
        }
        if removal_blocked {
            if rollback_persistence_on_error {
                rollback_created_thread_persistence(&self.thread_store, thread_id).await;
            }
            return Err(CodexErr::InvalidRequest(format!(
                "thread {thread_id} or its parent is being deleted"
            )));
        }
        if agent_close_blocked {
            if rollback_persistence_on_error {
                rollback_created_thread_persistence(&self.thread_store, thread_id).await;
            }
            return Err(CodexErr::InvalidRequest(format!(
                "agent {thread_id} or its parent is closing"
            )));
        }
        Err(CodexErr::InvalidRequest(format!(
            "thread {thread_id} is already running"
        )))
    }
}
