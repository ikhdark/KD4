use super::*;

const TYPED_ACTOR_HEARTBEAT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

impl AgentControl {
    /// The turn that this tree's root is running now, for a non-root agent whose captured
    /// work belongs to that root. The caller decides whether its turn may act for it.
    pub(crate) async fn current_root_turn(
        &self,
        captured: &(String, String),
    ) -> Option<(String, String)> {
        let root_id = ThreadId::from(self.session_id);
        if root_id.to_string() != captured.0 {
            return None;
        }
        let root = self.upgrade().ok()?.get_thread(root_id).await.ok()?;
        // Leaf lock: nothing is awaited while the root's active turn is held.
        let active = root.codex.session.active_turn.lock().await;
        let root_turn = &active.as_ref()?.task.as_ref()?.turn_context;
        (root_turn.validation_root_turn.0 == captured.0
            && !root_turn.session_source.is_non_root_agent())
        .then(|| root_turn.validation_root_turn.clone())
    }

    /// Whether this tree's root runs a turn, which is what can answer a waiting worker.
    pub(crate) async fn root_turn_runs(&self) -> bool {
        let Ok(state) = self.upgrade() else { return false };
        let Ok(root) = state.get_thread(ThreadId::from(self.session_id)).await else { return false };
        root.codex.session.active_turn.lock().await.as_ref().is_some_and(|turn| turn.task.is_some())
    }

    /// Heartbeats a bound typed agent for as long as this loaded runtime lives. A finished turn
    /// idles instead of exiting, so follow-up and correction turns stay covered; a resumed or
    /// reloaded runtime gets its own watcher.
    pub(crate) fn start_typed_actor_heartbeat_watcher(
        &self,
        agent_path: AgentPath,
        thread_id: ThreadId,
        thread: &Arc<crate::CodexThread>,
    ) {
        let control = self.clone();
        let runtime = Arc::downgrade(thread);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(TYPED_ACTOR_HEARTBEAT_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                let status = match runtime.upgrade() {
                    Some(thread) if thread.is_running() => thread.agent_status().await,
                    _ => break,
                };
                let progress = match typed_actor_heartbeat(&status) {
                    TypedActorHeartbeat::Renew { progress } => progress,
                    TypedActorHeartbeat::Idle => continue,
                    TypedActorHeartbeat::Stop => break,
                };
                let Some(binding) = control
                    .task_coordinator()
                    .binding_for_agent_path(&agent_path)
                else {
                    warn!(target: "codex_core::agent::control", %thread_id, %agent_path, "live typed agent has no durable binding to heartbeat");
                    continue;
                };
                if binding.thread_id.as_deref() != Some(thread_id.to_string().as_str()) {
                    warn!(target: "codex_core::agent::control", %thread_id, %agent_path, "live typed agent binding points at a different thread");
                    continue;
                }
                match control
                    .task_coordinator()
                    .heartbeat_typed_actor_binding_if_due(&binding, progress)
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => warn!(target: "codex_core::agent::control",
                        %thread_id,
                        attempt_id = %binding.attempt_id,
                        "live typed actor heartbeat was rejected"
                    ),
                    Err(error) => warn!(target: "codex_core::agent::control",
                        %thread_id,
                        attempt_id = %binding.attempt_id,
                        %error,
                        "live typed actor heartbeat failed"
                    ),
                }
            }
        });
    }

    /// Watches a bound agent runtime this control just resumed or reloaded. Reattachment to a
    /// runtime that was already running keeps that runtime's existing watcher.
    pub(super) fn watch_loaded_typed_actor(
        &self,
        agent_path: Option<AgentPath>,
        loaded: &crate::thread_manager::NewThread,
    ) {
        if loaded.was_already_running {
            return;
        }
        if let Some(agent_path) = agent_path
            && self
                .task_coordinator()
                .binding_for_agent_path(&agent_path)
                .is_some()
        {
            self.start_typed_actor_heartbeat_watcher(agent_path, loaded.thread_id, &loaded.thread);
        }
    }

    pub(crate) async fn reconcile_live_typed_actor_heartbeats(
        &self,
    ) -> codex_agent_task_store::StoreResult<()> {
        let Ok(state) = self.upgrade() else {
            return Ok(());
        };
        for metadata in self.state.live_agents() {
            let (Some(agent_path), Some(thread_id)) = (metadata.agent_path, metadata.agent_id)
            else {
                continue;
            };
            let Some(binding) = self.task_coordinator().binding_for_agent_path(&agent_path) else {
                continue;
            };
            if binding.thread_id.as_deref() != Some(thread_id.to_string().as_str()) {
                continue;
            }
            // A restored but unloaded attempt is resumable, not a live
            // actor entitled to renewal.
            let Ok(thread) = state.get_thread(thread_id).await else {
                continue;
            };
            let TypedActorHeartbeat::Renew { progress } =
                typed_actor_heartbeat(&thread.agent_status().await)
            else {
                continue;
            };
            match self
                .task_coordinator()
                .heartbeat_typed_actor_binding_if_due(&binding, progress)
                .await
            {
                Ok(true) => {}
                Ok(false) => warn!(target: "codex_core::agent::control",
                    %thread_id,
                    attempt_id = %binding.attempt_id,
                    "live typed actor heartbeat was rejected during reconciliation"
                ),
                Err(error) => warn!(target: "codex_core::agent::control",
                    %thread_id,
                    attempt_id = %binding.attempt_id,
                    %error,
                    "live typed actor heartbeat failed during reconciliation"
                ),
            }
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
enum TypedActorHeartbeat {
    Renew { progress: bool },
    Idle,
    Stop,
}

/// A running turn is working even inside one long model call or command, so it defers
/// nonproductive recovery; pending and interrupted agents only stay live. A finished turn must not
/// renew a settled actor, but a follow-up turn may still start on the same runtime.
fn typed_actor_heartbeat(status: &AgentStatus) -> TypedActorHeartbeat {
    match status {
        AgentStatus::Running => TypedActorHeartbeat::Renew { progress: true },
        AgentStatus::PendingInit | AgentStatus::Interrupted => {
            TypedActorHeartbeat::Renew { progress: false }
        }
        AgentStatus::Completed(_)
        | AgentStatus::CompletedWithSurface { .. }
        | AgentStatus::Stopped { .. }
        | AgentStatus::Errored(_) => TypedActorHeartbeat::Idle,
        AgentStatus::Shutdown | AgentStatus::NotFound => TypedActorHeartbeat::Stop,
    }
}
