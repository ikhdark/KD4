use super::*;
use super::super::residency::is_v2_resident_session_source;
use tracing::Instrument;

const V2_COLD_LOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

struct V2AgentLoadOwner {
    thread_id: ThreadId,
    completion: Arc<watch::Sender<V2AgentLoadCompletion>>,
    flights: Arc<std::sync::Mutex<HashMap<ThreadId, Arc<watch::Sender<V2AgentLoadCompletion>>>>>,
    completed: bool,
}

impl V2AgentLoadOwner {
    fn finish(mut self, result: &CodexResult<()>) {
        let completion = match result {
            Ok(()) => V2AgentLoadCompletion::Succeeded,
            Err(CodexErr::AgentLimitReached { max_threads }) => {
                V2AgentLoadCompletion::CapacityExceeded {
                    max_threads: *max_threads,
                }
            }
            Err(CodexErr::ThreadNotFound(thread_id)) => {
                V2AgentLoadCompletion::ThreadNotFound(*thread_id)
            }
            Err(error) => V2AgentLoadCompletion::Failed(Arc::from(error.to_string())),
        };
        self.complete(completion);
    }

    fn complete(&mut self, completion: V2AgentLoadCompletion) {
        let _ = self.completion.send_replace(completion);
        let mut flights = self
            .flights
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if flights
            .get(&self.thread_id)
            .is_some_and(|current| Arc::ptr_eq(current, &self.completion))
        {
            flights.remove(&self.thread_id);
        }
        self.completed = true;
    }
}

impl Drop for V2AgentLoadOwner {
    fn drop(&mut self) {
        if !self.completed {
            self.complete(V2AgentLoadCompletion::Cancelled);
        }
    }
}

enum V2AgentLoadFlight {
    Owner(V2AgentLoadOwner),
    Follower(watch::Receiver<V2AgentLoadCompletion>),
}

impl AgentControl {
    pub(crate) async fn ensure_v2_agent_loaded(
        &self,
        config: Config,
        thread_id: ThreadId,
    ) -> CodexResult<()> {
        self.ensure_v2_agent_loaded_with_history(config, thread_id, None)
            .await
    }

    async fn ensure_v2_agent_loaded_with_history(
        &self,
        config: Config,
        thread_id: ThreadId,
        history: Option<(InitialHistory, SessionSource, Option<ThreadId>)>,
    ) -> CodexResult<()> {
        // A timeout ends observation, never an owner that may have published a runtime.
        tokio::time::timeout(
            V2_COLD_LOAD_TIMEOUT,
            self.observe_v2_agent_load(config, thread_id, history),
        ).await.map_err(|_| CodexErr::InvalidRequest(format!(
            "timed out observing V2 agent {thread_id} load after {V2_COLD_LOAD_TIMEOUT:?}; any in-flight load retains ownership"
        )))?
    }

    async fn observe_v2_agent_load(
        &self,
        config: Config,
        thread_id: ThreadId,
        history: Option<(InitialHistory, SessionSource, Option<ThreadId>)>,
    ) -> CodexResult<()> {
        let state = self.upgrade()?;
        if self
            .use_loaded_v2_agent_or_clear_stopped(&state, thread_id)
            .await?
        {
            return Ok(());
        }
        if self.state.agent_metadata_for_thread(thread_id).is_none() {
            return Err(CodexErr::ThreadNotFound(thread_id));
        }

        loop {
            match self.begin_v2_agent_load(thread_id) {
                V2AgentLoadFlight::Owner(load_owner) => {
                    let control = self.clone();
                    let load_state = Arc::clone(&state);
                    // The keyed load owns its lifecycle independently of any one waiter. If the
                    // caller is cancelled after the runtime enters the manager, the load must
                    // still commit residency and publish completion instead of leaking an
                    // uncharged runtime.
                    let load_task = tokio::spawn(
                        async move {
                            let result = control
                                .load_v2_agent_as_owner(&load_state, config, thread_id, history)
                                .await;
                            load_owner.finish(&result);
                            result
                        }
                        .in_current_span(),
                    );
                    return match load_task.await {
                        Ok(result) => result,
                        Err(error) => Err(CodexErr::Fatal(format!(
                            "V2 agent load task failed for {thread_id}: {error}"
                        ))),
                    };
                }
                V2AgentLoadFlight::Follower(completion) => {
                    let completion = Self::wait_for_v2_agent_load(completion).await;
                    if self
                        .use_loaded_v2_agent_or_clear_stopped(&state, thread_id)
                        .await?
                    {
                        return Ok(());
                    }
                    if self.state.agent_metadata_for_thread(thread_id).is_none() {
                        return Err(CodexErr::ThreadNotFound(thread_id));
                    }
                    match completion {
                        V2AgentLoadCompletion::CapacityExceeded { max_threads } => {
                            return Err(CodexErr::AgentLimitReached { max_threads });
                        }
                        V2AgentLoadCompletion::ThreadNotFound(thread_id) => {
                            return Err(CodexErr::ThreadNotFound(thread_id));
                        }
                        V2AgentLoadCompletion::Failed(error) => {
                            return Err(CodexErr::Fatal(format!(
                                "failed to load V2 agent {thread_id}: {error}"
                            )));
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    pub(in crate::agent::control) async fn retire_cold_v2_agent(
        &self,
        state: &Arc<ThreadManagerState>,
        thread_id: ThreadId,
    ) -> bool {
        loop {
            if self.state.agent_metadata_for_thread(thread_id).is_none() {
                return false;
            }
            match self.begin_v2_agent_load(thread_id) {
                V2AgentLoadFlight::Follower(completion) => {
                    Self::wait_for_v2_agent_load(completion).await;
                }
                V2AgentLoadFlight::Owner(owner) => {
                    // Exclude cold loaders as well as registry publication.
                    // A loader that already owned the key has drained above.
                    let retired = state.cleanup_thread_if_absent(thread_id, || {
                        self.state.release_spawned_thread(thread_id);
                    }).await;
                    owner.finish(&Err(CodexErr::ThreadNotFound(thread_id)));
                    return retired;
                }
            }
        }
    }

    fn begin_v2_agent_load(&self, thread_id: ThreadId) -> V2AgentLoadFlight {
        let mut flights = self
            .v2_load_flights
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(completion) = flights.get(&thread_id) {
            return V2AgentLoadFlight::Follower(completion.subscribe());
        }

        let (completion, _) = watch::channel(V2AgentLoadCompletion::Loading);
        let completion = Arc::new(completion);
        flights.insert(thread_id, Arc::clone(&completion));
        V2AgentLoadFlight::Owner(V2AgentLoadOwner {
            thread_id,
            completion,
            flights: Arc::clone(&self.v2_load_flights),
            completed: false,
        })
    }

    async fn wait_for_v2_agent_load(
        mut completion: watch::Receiver<V2AgentLoadCompletion>,
    ) -> V2AgentLoadCompletion {
        loop {
            let current = completion.borrow_and_update().clone();
            if !matches!(current, V2AgentLoadCompletion::Loading) {
                return current;
            }
            if completion.changed().await.is_err() {
                return V2AgentLoadCompletion::Cancelled;
            }
        }
    }

    pub(in crate::agent::control) async fn use_loaded_v2_agent_or_clear_stopped(
        &self,
        state: &Arc<ThreadManagerState>,
        thread_id: ThreadId,
    ) -> CodexResult<bool> {
        tokio::time::timeout(
            super::super::residency::RESIDENCY_ACQUISITION_TIMEOUT,
            self.use_loaded_v2_agent_or_clear_stopped_inner(state, thread_id),
        ).await.map_err(|_| CodexErr::UnsupportedOperation(format!(
            "agent {thread_id} residency transition is still in progress; retry after it completes"
        )))?
    }

    async fn use_loaded_v2_agent_or_clear_stopped_inner(
        &self,
        state: &Arc<ThreadManagerState>,
        thread_id: ThreadId,
    ) -> CodexResult<bool> {
        loop {
            let thread = match state.get_thread(thread_id).await {
                Ok(thread) => thread,
                Err(CodexErr::ThreadNotFound(_)) => {
                    state
                        .cleanup_thread_if_absent(thread_id, || {})
                        .await;
                    match state.get_thread(thread_id).await {
                        Ok(_) => continue,
                        Err(CodexErr::ThreadNotFound(_)) => return Ok(false),
                        Err(err) => return Err(err),
                    }
                }
                Err(err) => return Err(err),
            };
            if thread.is_running()
                && !self.touch_loaded_v2_residency(state, thread_id, &thread).await
            {
                continue;
            }
            if !thread.is_running() {
                // Stream closure triggers shutdown, not release. The bounded
                // observer can expire without cancelling admitted retirement.
                let retirement = thread.retire_stopped_generation().await?;
                if state
                    .remove_stopped_thread_if_same(thread_id, &thread, &retirement, || {})
                    .await?
                {
                    match state.get_thread(thread_id).await {
                        Ok(_) => continue,
                        Err(CodexErr::ThreadNotFound(_)) => return Ok(false),
                        Err(err) => return Err(err),
                    }
                }
                continue;
            }
            match state.get_thread(thread_id).await {
                Ok(current) if Arc::ptr_eq(&current, &thread) && thread.is_running() => {
                    return Ok(true);
                }
                Ok(_) => continue,
                Err(CodexErr::ThreadNotFound(_)) => {
                    state
                        .cleanup_thread_if_absent(thread_id, || {})
                        .await;
                    match state.get_thread(thread_id).await {
                        Ok(_) => continue,
                        Err(CodexErr::ThreadNotFound(_)) => return Ok(false),
                        Err(err) => return Err(err),
                    }
                }
                Err(err) => return Err(err),
            }
        }
    }

    async fn load_v2_agent_as_owner(
        &self,
        state: &Arc<ThreadManagerState>,
        config: Config,
        thread_id: ThreadId,
        loaded_history: Option<(InitialHistory, SessionSource, Option<ThreadId>)>,
    ) -> CodexResult<()> {
        if self
            .use_loaded_v2_agent_or_clear_stopped(state, thread_id)
            .await?
        {
            return Ok(());
        }
        if self.state.agent_metadata_for_thread(thread_id).is_none() {
            return Err(CodexErr::ThreadNotFound(thread_id));
        }


        let (initial_history, stored_source, stored_parent_thread_id) = match loaded_history {
            Some(history) => history,
            None => {
                let stored_thread = tokio::time::timeout(
                    V2_COLD_LOAD_TIMEOUT,
                    state.read_stored_thread(ReadThreadParams {
                        thread_id,
                        include_archived: true,
                        include_history: true,
                    }),
                ).await.map_err(|_| CodexErr::InvalidRequest(format!(
                    "timed out reading stored history for V2 agent {thread_id}"
                )))??;
                let stored_source = stored_thread.source.clone();
                let stored_parent_thread_id = stored_thread.parent_thread_id;
                let history = stored_thread
                    .history
                    .ok_or(CodexErr::ThreadNotFound(thread_id))?;
                let initial_history = InitialHistory::Resumed(ResumedHistory {
                    conversation_id: thread_id,
                    history: Arc::new(history.items),
                    rollout_path: stored_thread.rollout_path,
                    diagnostic_origins: history.diagnostic_origins,
                });
                (initial_history, stored_source, stored_parent_thread_id)
            }
        };
        let (session_source, _) = initial_history
            .get_resumed_session_sources()
            .unwrap_or((stored_source, None));
        if !is_v2_resident_session_source(&session_source) {
            return Err(CodexErr::ThreadNotFound(thread_id));
        }
        let cleanup_admission = PendingSpawnCleanupAdmission::try_reserve()?;
        let residency_slot = self
            .reserve_v2_residency_slot(state, Some(thread_id))
            .await?;
        let parent_thread_id = initial_history
            .get_resumed_parent_thread_id()
            .or(stored_parent_thread_id);

        match state
            .resume_thread_with_history_with_source(ResumeThreadWithHistoryOptions {
                config,
                initial_history,
                agent_control: self.clone(),
                session_source,
                parent_thread_id,
            })
            .await
        {
            Ok(reloaded_thread) => {
                let mut residency_slot = Some(residency_slot);
                state
                    .with_current_thread_generation(
                        reloaded_thread.thread_id,
                        &reloaded_thread.thread,
                        |lease| {
                            if let Some(slot) = residency_slot.take() {
                                slot.commit(lease, reloaded_thread.thread_id, &reloaded_thread.thread);
                            }
                        },
                    )
                    .await;
                if let Some(slot) = residency_slot {
                    PendingSpawnCleanup::new(
                        self.clone(),
                        reloaded_thread.thread,
                        thread_id,
                        None,
                        Some(slot),
                        cleanup_admission,
                    ).dispatch(PendingSpawnCleanupAction::ConfirmDetach);
                    if self.use_loaded_v2_agent_or_clear_stopped(state, thread_id).await? {
                        return Ok(());
                    }
                    return Err(CodexErr::InvalidRequest(format!(
                        "agent {thread_id} stopped before residency publication; retry with fresh history"
                    )));
                }
                self.watch_loaded_typed_actor(
                    self.state
                        .agent_metadata_for_thread(thread_id)
                        .and_then(|metadata| metadata.agent_path),
                    &reloaded_thread,
                );
                state
                    .notify_thread_created(reloaded_thread.thread_id, &reloaded_thread.thread)
                    .await;
                Ok(())
            }
            Err(err) => {
                drop(residency_slot);
                if self
                    .use_loaded_v2_agent_or_clear_stopped(state, thread_id)
                    .await?
                {
                    return Ok(());
                }
                Err(err)
            }
        }
    }
}
