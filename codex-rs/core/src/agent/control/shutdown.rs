use super::*;
use std::collections::HashSet;
use std::sync::Mutex;
use std::time::Duration;

const AGENT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
enum ShutdownOutcome {
    Completed(String),
    Missing(ThreadId),
    Died,
    Failed(Arc<str>),
}

impl ShutdownOutcome {
    fn from_result(result: CodexResult<String>) -> Self {
        match result {
            Ok(value) => Self::Completed(value),
            Err(CodexErr::ThreadNotFound(id)) => Self::Missing(id),
            Err(CodexErr::InternalAgentDied) => Self::Died,
            Err(error) => Self::Failed(Arc::from(error.to_string())),
        }
    }

    fn into_result(self) -> CodexResult<String> {
        match self {
            Self::Completed(value) => Ok(value),
            Self::Missing(id) => Err(CodexErr::ThreadNotFound(id)),
            Self::Died => Err(CodexErr::InternalAgentDied),
            Self::Failed(error) => Err(CodexErr::Fatal(error.to_string())),
        }
    }
}

type ShutdownObservation = watch::Receiver<Option<ShutdownOutcome>>;

#[derive(Default)]
pub(super) struct AgentShutdowns {
    runtimes: Mutex<HashMap<usize, ShutdownObservation>>,
}

async fn observe_shutdown(
    mut observation: ShutdownObservation,
    agent_id: ThreadId,
) -> CodexResult<String> {
    loop {
        if let Some(outcome) = observation.borrow_and_update().clone() {
            return outcome.into_result();
        }
        if observation.changed().await.is_err() {
            return Err(CodexErr::Fatal(format!("agent {agent_id} shutdown owner ended without a result")));
        }
    }
}

impl AgentControl {
    /// Ends the commands that a stopped worker left running. Nobody can use them any more.
    pub(crate) async fn end_worker_processes(&self, worker: ThreadId) {
        let Ok(state) = self.upgrade() else { return };
        let Ok(thread) = state.get_thread(worker).await else { return };
        if let Err(error) = thread.codex.session.close_unified_exec_processes().await {
            warn!(%worker, %error, "could not end every process of a stopped worker");
        }
    }

    fn start_live_agent_shutdown(
        &self,
        state: &Arc<ThreadManagerState>,
        agent_id: ThreadId,
        thread: Arc<crate::CodexThread>,
    ) -> ShutdownObservation {
        // The owner retains the Arc until it removes this entry, so its pointer
        // uniquely identifies the runtime even when the logical ID is reused.
        let key = Arc::as_ptr(&thread) as usize;
        let mut runtimes = self.shutdowns.runtimes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(observation) = runtimes.get(&key)
            && observation.has_changed().is_ok()
        {
            return observation.clone();
        }
        let (completion, observation) = watch::channel(None);
        runtimes.insert(key, observation.clone());
        let control = self.clone();
        let state = Arc::clone(state);
        tokio::spawn(async move {
            let result = control.shutdown_live_agent_to_completion(&state, agent_id, &thread).await;
            control.shutdowns.runtimes
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&key);
            completion.send_replace(Some(ShutdownOutcome::from_result(result)));
        });
        observation
    }

    async fn shutdown_live_agent_to_completion(
        &self,
        state: &Arc<ThreadManagerState>,
        agent_id: ThreadId,
        thread: &Arc<crate::CodexThread>,
    ) -> CodexResult<String> {
        let signal = if matches!(thread.agent_status().await, AgentStatus::Shutdown) {
            Ok(String::new())
        } else {
            thread.request_agent_shutdown().await
        };
        // Each session owns its persistence. Never hold a shared permit while
        // waiting for a generation's potentially unbounded retirement receipt.
        if Self::is_v2_resident_thread(thread) {
            let retirement = thread.wait_for_stopped_generation().await?;
            state
                .remove_stopped_thread_if_same(agent_id, thread, &retirement, || {
                    self.state.release_spawned_thread(agent_id);
                })
                .await?;
            if let crate::codex_thread::StoppedThreadRetirement::ConfirmedAfterLoopFailure(failure) =
                retirement
            {
                return Err(CodexErr::Fatal(failure.to_string()));
            }
        } else {
            thread.wait_until_drained().await?;
            state
                .remove_thread_if_same_with_cleanup(&agent_id, thread, || {
                    self.state.release_spawned_thread(agent_id);
                })
                .await;
        }
        signal
    }

    async fn persist_agent_edge_closed(
        &self,
        state: &ThreadManagerState,
        agent_id: ThreadId,
    ) -> CodexResult<()> {
        Self::require_agent_graph(state)?
            .close_thread_spawn_edge(agent_id)
            .await
            .map_err(|err| CodexErr::Fatal(err.to_string()))
    }

    pub(super) async fn rollback_current_agent_tree(
        &self,
        state: &Arc<ThreadManagerState>,
        agent_id: ThreadId,
        thread: &Arc<crate::CodexThread>,
    ) -> CodexResult<()> {
        let lease = state.acquire_thread_registry_lease(agent_id).await;
        if !state.get_thread(agent_id).await.is_ok_and(|current| Arc::ptr_eq(&current, thread)) {
            return Ok(());
        }
        let guard = self.state.begin_closing_agent_tree(agent_id);
        let persistence = async {
            let result = self.persist_agent_edge_closed(state, agent_id).await;
            // Retirement takes the same per-identity lease to detach. Do not
            // hold it while joining that owner.
            drop(lease);
            result
        };
        let _edge_guard = self.state.begin_closing_agent_tree(agent_id);
        let (shutdown, persistence) = tokio::join!(
            biased;
            self.shutdown_agent_tree_to_completion(state, agent_id, Some(thread), guard),
            persistence,
        );
        match (persistence, shutdown) {
            (Ok(()), Ok(_) | Err(CodexErr::ThreadNotFound(_) | CodexErr::InternalAgentDied)) => Ok(()),
            (Err(error), Ok(_) | Err(CodexErr::ThreadNotFound(_) | CodexErr::InternalAgentDied)) => {
                Err(CodexErr::Fatal(format!("failed to persist closed spawn edge: {error}")))
            }
            (Ok(()), Err(error)) => Err(error),
            (Err(persistence), Err(shutdown)) => Err(CodexErr::Fatal(format!(
                "failed to persist closed spawn edge ({persistence}); subtree shutdown failed ({shutdown})"
            ))),
        }
    }

    async fn shutdown_agent_tree_to_completion(
        &self,
        state: &Arc<ThreadManagerState>,
        agent_id: ThreadId,
        expected_root: Option<&Arc<crate::CodexThread>>,
        mut guard: crate::agent::AgentTreeClosingGuard,
    ) -> CodexResult<String> {
        let mut ordered_ids = vec![agent_id];
        let mut seen = HashSet::from([agent_id]);
        let mut live = HashMap::new();
        let root = match expected_root {
            Some(thread) => Some(Arc::clone(thread)),
            None => state.get_thread(agent_id).await.ok(),
        };
        if let Some(thread) = root {
            let observation = self.start_live_agent_shutdown(state, agent_id, Arc::clone(&thread));
            live.insert(agent_id, (thread, observation));
        }

        // The target is known without graph I/O, but descendant membership
        // may have been reparented durably since it was last observed locally.
        // Reconcile membership before stopping any descendants. Mark newly
        // discovered parents and reconcile again for concurrently admitted children.
        let mut topology_error = None;
        loop {
            let snapshot = match self.live_thread_spawn_descendants(agent_id).await {
                Ok(ids) => ids,
                Err(error) => {
                    topology_error = Some(error);
                    state.retained_agent_subtree(agent_id, Some(&self.state)).await?
                }
            };
            let discovered = snapshot.into_iter().filter(|id| seen.insert(*id)).collect::<Vec<_>>();
            if discovered.is_empty() {
                break;
            }
            guard.mark_threads(discovered.iter().copied());
            for id in discovered.iter().copied() {
                if let Ok(thread) = state.get_thread(id).await {
                    let observation = self.start_live_agent_shutdown(state, id, Arc::clone(&thread));
                    live.insert(id, (thread, observation));
                }
            }
            ordered_ids.extend(discovered);
        }

        let guard = Arc::new(guard);
        let results = futures::future::join_all(ordered_ids.into_iter().map(|id| {
            let mut observation = live.get(&id).map(|(_, observation)| observation.clone());
            if observation.is_none() {
                // A cold identity may be in the middle of loading. Keep its
                // closing fence alive until the load/removal owner settles.
                let control = self.clone();
                let state = Arc::clone(state);
                let closing = Arc::clone(&guard);
                let (completion, receiver) = watch::channel(None);
                tokio::spawn(async move {
                    let result = if control.retire_cold_v2_agent(&state, id).await {
                        Ok(String::new())
                    } else {
                        match state.get_thread(id).await {
                            Ok(thread) => {
                                let observation = control.start_live_agent_shutdown(&state, id, Arc::clone(&thread));
                                let result = observe_shutdown(observation, id).await;
                                thread.wait_until_terminated().await;
                                result
                            }
                            Err(error) => Err(error),
                        }
                    };
                    completion.send_replace(Some(ShutdownOutcome::from_result(result)));
                    drop(closing);
                });
                observation = Some(receiver);
            }
            async move {
                let Some(observation) = observation else {
                    return (id, Err(CodexErr::ThreadNotFound(id)));
                };
                let result = tokio::time::timeout(AGENT_SHUTDOWN_TIMEOUT, observe_shutdown(observation, id))
                    .await.unwrap_or_else(|_| Err(CodexErr::Fatal(format!(
                        "timed out waiting for agent {id} to terminate after {AGENT_SHUTDOWN_TIMEOUT:?}"
                    ))));
                (id, result)
            }
        })).await;

        let mut results = results.into_iter();
        let mut result = results.next().map(|(_, result)| result).unwrap_or_else(|| Ok(String::new()));
        for (descendant, descendant_result) in results {
            match descendant_result {
                Ok(_) | Err(CodexErr::ThreadNotFound(_) | CodexErr::InternalAgentDied) => {}
                Err(error) if matches!(result, Ok(_) | Err(CodexErr::ThreadNotFound(_) | CodexErr::InternalAgentDied)) => {
                    result = Err(error);
                }
                Err(error) => warn!(%error, "additional failure while shutting down descendant agent {descendant}"),
            }
        }
        if let Some(error) = topology_error
            && matches!(result, Ok(_) | Err(CodexErr::ThreadNotFound(_) | CodexErr::InternalAgentDied))
        {
            result = Err(error);
        }
        tokio::spawn(async move {
            for (thread, _) in live.into_values() {
                thread.wait_until_terminated().await;
            }
            drop(guard);
        });
        result
    }
}
