use super::*;
use tracing::instrument;

/// What startup recovery did to the history that the thread was opened with.
pub enum RecoveredHistory {
    Unchanged,
    /// Records this writer added behind the opened history, which is otherwise unchanged.
    Appended(Vec<codex_protocol::protocol::RolloutItem>),
    /// The whole history, when the added records cannot be told apart.
    Reloaded(codex_thread_store::StoredThreadHistory),
}

impl CodexThread {
    /// Reattachment requires both a readable prefix and its indexed metadata.
    pub async fn persist_for_reattachment(&self) -> codex_thread_store::ThreadStoreResult<()> {
        self.codex.session.live_thread().persist().await
    }

    /// Reuse the checked pre-open snapshot unless recovery published visible history.
    pub async fn history_after_startup_recovery(&self) -> codex_thread_store::ThreadStoreResult<RecoveredHistory> {
        let live = self.codex.session.live_thread();
        if !live.history_changed_since_open().await {
            return Ok(RecoveredHistory::Unchanged);
        }
        live.flush().await?;
        if let Some(items) = live.history_appended_since_open().await? {
            return Ok(RecoveredHistory::Appended(items));
        }
        live.load_history(/*include_archived*/ true).await.map(RecoveredHistory::Reloaded)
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
            options.supports_openai_form_elicitation,
            /*recover_descendants*/ false,
        ))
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
        let config = reconstruction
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
            supports_openai_form_elicitation,
            /*recover_descendants*/ true,
        ))
        .await
    }

    /// Fork an already-loaded rollout. Its settings are reconstructed from
    /// that same history.
    #[allow(clippy::too_many_arguments)]
    pub async fn fork_thread_from_history_with_settings(
        &self,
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
        let fork_origins = match &mut history {
            InitialHistory::Resumed(resumed) => std::mem::take(&mut resumed.diagnostic_origins),
            _ => DiagnosticOrigins::new(),
        };
        let history = fork_history(history);
        let config = reconstruction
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
        if let Err(err) = new_thread.thread.codex.session.persist_thread_settings_snapshot().await {
            self.rollback_thread_spawn(new_thread.thread_id, &new_thread.thread)
                .await;
            return Err(err.into());
        }
        Ok(new_thread)
    }
}
