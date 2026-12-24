use super::*;
use tracing::instrument;

impl CodexThread {
    /// Reattachment requires both a readable prefix and its indexed metadata.
    pub async fn persist_for_reattachment(&self) -> codex_thread_store::ThreadStoreResult<()> {
        self.codex.session.live_thread().persist().await
    }

    /// Reuse the checked pre-open snapshot unless recovery published visible history.
    pub async fn history_after_startup_recovery(&self) -> codex_thread_store::ThreadStoreResult<Option<codex_thread_store::StoredThreadHistory>> {
        let live = self.codex.session.live_thread();
        if !live.history_changed_since_open().await {
            return Ok(None);
        }
        live.flush().await?;
        live.load_history(/*include_archived*/ true).await.map(Some)
    }
}

impl ThreadManager {
    /// Builds the default option set used by [`Self::start_thread`].
    ///
    /// Callers that need specialized startup behavior can modify the returned
    /// options before passing them to [`Self::start_thread_with_options`].
    pub fn start_thread_options(&self, config: Config) -> StartThreadOptions {
        StartThreadOptions {
            config,
            initial_history: InitialHistory::New,
            session_source: None,
            thread_source: None,
            dynamic_tools: Vec::new(),
            metrics_service_name: None,
            parent_trace: None,
            thread_extension_init: ExtensionDataInit::default(),
            supports_openai_form_elicitation: false,
        }
    }

    pub async fn start_thread(&self, config: Config) -> CodexResult<NewThread> {
        // Box the delegated thread-spawn future so this convenience wrapper does
        // not inline the full spawn path into every caller's async state.
        Box::pin(self.start_thread_with_options(self.start_thread_options(config))).await
    }

    pub async fn start_thread_with_options(
        &self,
        options: StartThreadOptions,
    ) -> CodexResult<NewThread> {
        self.start_thread_with_options_and_fork_source(
            options,
            /*forked_from_thread_id*/ None,
            DiagnosticOrigins::new(),
        )
        .await
    }

    async fn start_thread_with_options_and_fork_source(
        &self,
        options: StartThreadOptions,
        forked_from_thread_id: Option<ThreadId>,
        diagnostic_origins: DiagnosticOrigins,
    ) -> CodexResult<NewThread> {
        let _resume_guard = self.state.acquire_resume_lease(&options.initial_history).await;
        let agent_control = self.agent_control(&options.config);
        let (resumed_session_source, resumed_thread_source) = options
            .initial_history
            .get_resumed_session_sources()
            .unwrap_or_else(|| (self.state.session_source.clone(), None));
        let session_source = options.session_source.unwrap_or(resumed_session_source);
        let thread_source = options.thread_source.or(resumed_thread_source);
        Box::pin(self.state.spawn_thread_with_source(
            options.config,
            options.initial_history,
            diagnostic_origins,
            Arc::clone(&self.state.auth_manager),
            Arc::clone(&self.state.models_manager),
            agent_control,
            session_source,
            /*parent_thread_id*/ None,
            forked_from_thread_id,
            thread_source,
            options.dynamic_tools,
            options.metrics_service_name,
            /*inherited_environments*/ None,
            /*inherited_exec_policy*/ None,
            options.parent_trace,
            options.thread_extension_init,
            options.supports_openai_form_elicitation,
            /*resume_setup*/ None,
        ))
        .await
    }

    // TODO(jif) merge with fork_agent
    pub async fn resume_thread_from_rollout(
        &self,
        config: Config,
        rollout_path: PathBuf,
        auth_manager: Arc<AuthManager>,
        parent_trace: Option<W3cTraceContext>,
        supports_openai_form_elicitation: bool,
    ) -> CodexResult<NewThread> {
        let initial_history = self.initial_history_from_rollout_path(rollout_path).await?;
        Box::pin(self.resume_thread_with_history(
            config,
            initial_history,
            auth_manager,
            parent_trace,
            supports_openai_form_elicitation,
        ))
        .await
    }

    #[instrument(target = "codex_core::thread_manager", level = "trace", skip_all)]
    pub async fn resume_thread_with_history(
        &self,
        config: Config,
        initial_history: InitialHistory,
        auth_manager: Arc<AuthManager>,
        parent_trace: Option<W3cTraceContext>,
        supports_openai_form_elicitation: bool,
    ) -> CodexResult<NewThread> {
        self.resume_thread_with_history_and_settings(
            config,
            initial_history,
            auth_manager,
            parent_trace,
            supports_openai_form_elicitation,
            ThreadSettingsReconstruction::default(),
        )
        .await
    }

    #[instrument(target = "codex_core::thread_manager", level = "trace", skip_all)]
    pub async fn resume_thread_with_history_and_settings(
        &self,
        config: Config,
        initial_history: InitialHistory,
        auth_manager: Arc<AuthManager>,
        parent_trace: Option<W3cTraceContext>,
        supports_openai_form_elicitation: bool,
        reconstruction: ThreadSettingsReconstruction,
    ) -> CodexResult<NewThread> {
        let manager = Self { state: Arc::clone(&self.state) };
        // Resume owns storage/publication across RPC cancellation. Move the
        // request's startup route across this task boundary, not its lifetime.
        let resume = codex_mcp::StartupElicitationHandler::inherit(async move {
            manager.resume_thread_owned(
                config, initial_history, auth_manager, parent_trace,
                supports_openai_form_elicitation, reconstruction,
            ).await
        });
        tokio::spawn(resume)
            .await
            .map_err(|error| CodexErr::Fatal(format!("thread resume owner failed: {error}")))?
    }

    async fn resume_thread_owned(
        &self,
        config: Config,
        initial_history: InitialHistory,
        auth_manager: Arc<AuthManager>,
        parent_trace: Option<W3cTraceContext>,
        supports_openai_form_elicitation: bool,
        reconstruction: ThreadSettingsReconstruction,
    ) -> CodexResult<NewThread> {
        let _resume_guard = self.state.acquire_resume_lease(&initial_history).await;
        // Explicit resume auth may differ from the manager's startup auth.
        // Use the same catalog for settings reconstruction and inference.
        let models_manager = if Arc::ptr_eq(&auth_manager, &self.state.auth_manager) {
            Arc::clone(&self.state.models_manager)
        } else {
            build_models_manager(&config, Arc::clone(&auth_manager))
        };
        let (config, persisted_settings) = reconstruction
            .apply_to(config, &initial_history, &models_manager)
            .await?;
        let agent_control = self.agent_control(&config);
        let (session_source, thread_source) = initial_history
            .get_resumed_session_sources()
            .unwrap_or_else(|| (self.state.session_source.clone(), None));
        Box::pin(self.state.spawn_thread_with_source(
            config,
            initial_history,
            DiagnosticOrigins::new(),
            auth_manager,
            models_manager,
            agent_control,
            session_source,
            /*parent_thread_id*/ None,
            /*forked_from_thread_id*/ None,
            thread_source,
            Vec::new(),
            /*metrics_service_name*/ None,
            /*inherited_environments*/ None,
            /*inherited_exec_policy*/ None,
            parent_trace,
            /*thread_extension_init*/ ExtensionDataInit::default(),
            supports_openai_form_elicitation,
            Some(ResumedRuntimeSetup {
                settings: persisted_settings,
                recover_descendants: true,
            }),
        ))
        .await
    }

    /// Fork an existing thread by snapshotting rollout history according to
    /// `snapshot` and starting a new thread with identical configuration
    /// (unless overridden by the caller's `config`). The new thread will have
    /// a fresh id.
    pub async fn fork_thread<S>(
        &self,
        snapshot: S,
        config: Config,
        path: PathBuf,
        thread_source: Option<ThreadSource>,
        parent_trace: Option<W3cTraceContext>,
    ) -> CodexResult<NewThread>
    where
        S: Into<ForkSnapshot>,
    {
        let snapshot = snapshot.into();
        let history = self.initial_history_from_rollout_path(path).await?;
        self.fork_thread_from_history(
            snapshot,
            config,
            history,
            thread_source,
            parent_trace,
            /*supports_openai_form_elicitation*/ false,
        )
        .await
    }

    async fn initial_history_from_rollout_path(
        &self,
        rollout_path: PathBuf,
    ) -> CodexResult<InitialHistory> {
        let requested_rollout_path = codex_rollout::plain_rollout_path(&rollout_path);
        let stored_thread = self
            .state
            .thread_store
            .read_thread_by_rollout_path(
                rollout_path,
                /*include_archived*/ true,
                /*include_history*/ true,
            )
            .await
            .map_err(thread_store_rollout_read_error)?;
        stored_thread_to_initial_history(stored_thread, Some(requested_rollout_path))
    }

    /// Fork an existing thread from already-loaded store history.
    pub async fn fork_thread_from_history<S>(
        &self,
        snapshot: S,
        config: Config,
        history: InitialHistory,
        thread_source: Option<ThreadSource>,
        parent_trace: Option<W3cTraceContext>,
        supports_openai_form_elicitation: bool,
    ) -> CodexResult<NewThread>
    where
        S: Into<ForkSnapshot>,
    {
        self.fork_thread_from_history_with_settings(
            snapshot,
            config,
            history,
            thread_source,
            parent_trace,
            supports_openai_form_elicitation,
            ThreadSettingsReconstruction::default(),
        )
        .await
    }

    /// Fork an already-loaded rollout after reconstructing settings from the
    /// exact truncated history prefix.
    #[allow(clippy::too_many_arguments)]
    pub async fn fork_thread_from_history_with_settings<S>(
        &self,
        snapshot: S,
        config: Config,
        history: InitialHistory,
        thread_source: Option<ThreadSource>,
        parent_trace: Option<W3cTraceContext>,
        supports_openai_form_elicitation: bool,
        reconstruction: ThreadSettingsReconstruction,
    ) -> CodexResult<NewThread>
    where
        S: Into<ForkSnapshot>,
    {
        self.fork_thread_with_initial_history(
            snapshot.into(),
            config,
            history,
            thread_source,
            parent_trace,
            supports_openai_form_elicitation,
            reconstruction,
        )
        .await
    }

    // Keeping the lineage, transport, and reconstruction inputs explicit makes
    // this private fork boundary auditable at its two construction sites.
    #[allow(clippy::too_many_arguments)]
    async fn fork_thread_with_initial_history(
        &self,
        snapshot: ForkSnapshot,
        config: Config,
        mut history: InitialHistory,
        thread_source: Option<ThreadSource>,
        parent_trace: Option<W3cTraceContext>,
        supports_openai_form_elicitation: bool,
        reconstruction: ThreadSettingsReconstruction,
    ) -> CodexResult<NewThread> {
        // `forked_from_id()` describes this history's existing lineage. When
        // forking a resumed thread, the child copies the resumed thread itself.
        let source_thread_id = match &history {
            InitialHistory::Resumed(resumed) => Some(resumed.conversation_id),
            InitialHistory::Forked(_) => history.forked_from_id(),
            InitialHistory::New | InitialHistory::Cleared => None,
        };
        let interrupted_marker = InterruptedTurnHistoryMarker::from_config(&config);
        let mut fork_origins = match &mut history {
            InitialHistory::Resumed(resumed) => std::mem::take(&mut resumed.diagnostic_origins),
            _ => DiagnosticOrigins::new(),
        };
        let history =
            fork_history_from_snapshot(snapshot, history, interrupted_marker, &mut fork_origins);
        let (config, persisted_settings) = reconstruction
            .apply_to(config, &history, &self.state.models_manager)
            .await?;
        let options = StartThreadOptions {
            initial_history: history,
            thread_source,
            parent_trace,
            supports_openai_form_elicitation,
            ..self.start_thread_options(config)
        };
        let new_thread = Box::pin(self.start_thread_with_options_and_fork_source(
            options,
            source_thread_id,
            fork_origins,
        ))
        .await?;
        if let Err(err) = self
            .state
            .restore_reconstructed_runtime_settings(
                &new_thread,
                &persisted_settings,
                /*persist_snapshot*/ true,
            )
            .await
        {
            self.rollback_thread_spawn(new_thread.thread_id, &new_thread.thread)
                .await;
            return Err(err);
        }
        Ok(new_thread)
    }
}
