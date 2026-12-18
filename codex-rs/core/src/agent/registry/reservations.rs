use super::*;
use rand::prelude::IndexedRandom;
use rand::prelude::IteratorRandom;
use std::collections::hash_map::Entry;

impl AgentRegistry {
    pub(crate) fn reserve_spawn(self: &Arc<Self>) -> SpawnReservation {
        SpawnReservation {
            state: Arc::clone(self),
            active: true,
            reserved_agent_path: None,
            parent_thread_id: None,
        }
    }

    pub(crate) fn begin_closing_agent_tree(
        self: &Arc<Self>,
        root_thread_id: ThreadId,
    ) -> AgentTreeClosingGuard {
        let mut guard = AgentTreeClosingGuard {
            state: Arc::clone(self),
            thread_ids: HashSet::new(),
        };
        guard.mark_threads([root_thread_id]);
        guard
    }

    fn register_spawned_thread(
        &self,
        mut agent_metadata: AgentMetadata,
        parent_thread_id: Option<ThreadId>,
    ) -> Result<()> {
        let Some(thread_id) = agent_metadata.agent_id else {
            return Err(CodexErr::Fatal(
                "cannot register a spawned agent without a thread id".to_string(),
            ));
        };
        let mut active_agents = self
            .active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(parent_thread_id) = parent_thread_id
            && active_agents
                .closing_threads
                .contains_key(&parent_thread_id)
        {
            return Err(parent_closing_error(parent_thread_id));
        }
        agent_metadata.last_task_message =
            agent_metadata.last_task_message.map(bounded_task_message);
        let key = agent_metadata
            .agent_path
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("thread:{thread_id}"));
        if active_agents
            .agent_tree
            .values()
            .any(|metadata| metadata.agent_id == Some(thread_id))
        {
            return Err(CodexErr::UnsupportedOperation(format!(
                "agent thread {thread_id} is already registered"
            )));
        }
        if active_agents
            .agent_tree
            .get(&key)
            .is_some_and(|metadata| metadata.agent_id.is_some())
        {
            return Err(CodexErr::UnsupportedOperation(format!(
                "agent path `{key}` already exists"
            )));
        }
        if let Some(agent_nickname) = agent_metadata.agent_nickname.clone() {
            active_agents.used_agent_nicknames.insert(agent_nickname);
        }
        // Latch here, matching the non-root filter `has_live_agents` applies, so
        // the agent tool surface survives a child that finishes before the next
        // turn assembles its prompt.
        if !agent_metadata
            .agent_path
            .as_ref()
            .is_some_and(AgentPath::is_root)
        {
            self.ever_had_live_agents.store(true, Ordering::Release);
        }
        if let Some(parent) = parent_thread_id
            && active_agents.parents.insert(thread_id, parent) != Some(parent)
        {
            self.note_spawn_edge_change();
        }
        active_agents.agent_tree.insert(key, agent_metadata);
        Ok(())
    }

    fn ensure_parent_open(&self, parent_thread_id: ThreadId) -> Result<()> {
        let mut active_agents = self
            .active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if active_agents
            .closing_threads
            .contains_key(&parent_thread_id)
        {
            return Err(parent_closing_error(parent_thread_id));
        }
        let count = active_agents
            .parent_spawn_reservations
            .entry(parent_thread_id)
            .or_default();
        *count = count.saturating_add(1);
        Ok(())
    }

    /// Whether a spawn under `parent_thread_id` is reserved here but not yet committed.
    pub(crate) fn has_parent_spawn_reservation(&self, parent_thread_id: ThreadId) -> bool {
        self.active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .parent_spawn_reservations
            .contains_key(&parent_thread_id)
    }

    fn release_parent_spawn_reservation(&self, parent_thread_id: ThreadId) {
        let mut active_agents = self
            .active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let remove_reservation = match active_agents
            .parent_spawn_reservations
            .entry(parent_thread_id)
        {
            Entry::Occupied(mut entry) if *entry.get() > 1 => {
                *entry.get_mut() -= 1;
                false
            }
            Entry::Occupied(entry) => {
                entry.remove();
                true
            }
            Entry::Vacant(_) => false,
        };
        if remove_reservation
            && active_agents
                .closing_threads
                .get(&parent_thread_id)
                .is_some_and(|guard_count| *guard_count == 0)
        {
            active_agents.closing_threads.remove(&parent_thread_id);
        }
    }

    fn mark_threads_closing(&self, thread_ids: &[ThreadId]) {
        let mut active_agents = self
            .active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for thread_id in thread_ids {
            active_agents.cold_recovery_generations.remove(thread_id);
            let count = active_agents.closing_threads.entry(*thread_id).or_default();
            *count = count.saturating_add(1);
        }
    }

    fn release_closing_threads(&self, thread_ids: &HashSet<ThreadId>) {
        let mut active_agents = self
            .active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for thread_id in thread_ids {
            let has_pending_spawn = active_agents
                .parent_spawn_reservations
                .contains_key(thread_id);
            match active_agents.closing_threads.entry(*thread_id) {
                Entry::Occupied(mut entry) if *entry.get() > 1 => {
                    *entry.get_mut() -= 1;
                }
                Entry::Occupied(mut entry) => {
                    if has_pending_spawn {
                        *entry.get_mut() = 0;
                    } else {
                        entry.remove();
                    }
                }
                Entry::Vacant(_) => {}
            }
        }
    }

    fn reserve_agent_nickname(&self, names: &[&str], preferred: Option<&str>) -> Option<String> {
        let mut active_agents = self
            .active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut reset_pool = false;
        let agent_nickname = if let Some(preferred) = preferred {
            preferred.to_string()
        } else {
            if names.is_empty() {
                return None;
            }
            let available_name = names
                .iter()
                .map(|name| format_agent_nickname(name, active_agents.nickname_reset_count))
                .filter(|name| !active_agents.used_agent_nicknames.contains(name))
                .choose(&mut rand::rng());
            if let Some(name) = available_name {
                name
            } else {
                active_agents.used_agent_nicknames.clear();
                active_agents.nickname_reset_count += 1;
                reset_pool = true;
                format_agent_nickname(
                    names.choose(&mut rand::rng())?,
                    active_agents.nickname_reset_count,
                )
            }
        };
        active_agents
            .used_agent_nicknames
            .insert(agent_nickname.clone());
        drop(active_agents);
        if reset_pool && let Some(metrics) = codex_otel::global() {
            let _ = metrics.counter("codex.multi_agent.nickname_pool_reset", /*inc*/ 1, &[]);
        }
        Some(agent_nickname)
    }

    fn reserve_agent_path(&self, agent_path: &AgentPath) -> Result<()> {
        let mut active_agents = self
            .active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match active_agents.agent_tree.entry(agent_path.to_string()) {
            Entry::Occupied(_) => Err(CodexErr::UnsupportedOperation(format!(
                "agent path `{agent_path}` already exists"
            ))),
            Entry::Vacant(entry) => {
                entry.insert(AgentMetadata {
                    agent_path: Some(agent_path.clone()),
                    ..Default::default()
                });
                Ok(())
            }
        }
    }

    fn release_reserved_agent_path(&self, agent_path: &AgentPath) {
        let mut active_agents = self
            .active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if active_agents
            .agent_tree
            .get(agent_path.as_str())
            .is_some_and(|metadata| metadata.agent_id.is_none())
        {
            active_agents.agent_tree.remove(agent_path.as_str());
        }
    }
}

pub(super) fn parent_closing_error(parent_thread_id: ThreadId) -> CodexErr {
    CodexErr::UnsupportedOperation(format!(
        "cannot spawn a child agent while parent agent {parent_thread_id} is closing"
    ))
}

impl AgentTreeClosingGuard {
    pub(crate) fn mark_threads(&mut self, thread_ids: impl IntoIterator<Item = ThreadId>) {
        let newly_marked = thread_ids
            .into_iter()
            .filter(|thread_id| self.thread_ids.insert(*thread_id))
            .collect::<Vec<_>>();
        if !newly_marked.is_empty() {
            self.state.mark_threads_closing(&newly_marked);
        }
    }
}

impl Drop for AgentTreeClosingGuard {
    fn drop(&mut self) {
        self.state.release_closing_threads(&self.thread_ids);
    }
}

impl SpawnReservation {
    pub(crate) fn reserve_agent_nickname_with_preference(
        &mut self,
        names: &[&str],
        preferred: Option<&str>,
    ) -> Result<String> {
        let agent_nickname = self
            .state
            .reserve_agent_nickname(names, preferred)
            .ok_or_else(|| {
                CodexErr::UnsupportedOperation("no available agent nicknames".to_string())
            })?;
        Ok(agent_nickname)
    }

    pub(crate) fn reserve_agent_path(&mut self, agent_path: &AgentPath) -> Result<()> {
        self.state.reserve_agent_path(agent_path)?;
        self.reserved_agent_path = Some(agent_path.clone());
        Ok(())
    }

    pub(crate) fn reserve_parent_thread(&mut self, parent_thread_id: ThreadId) -> Result<()> {
        self.state.ensure_parent_open(parent_thread_id)?;
        self.parent_thread_id = Some(parent_thread_id);
        Ok(())
    }


    /// Keep failed admission owned by the caller until its live child terminates.
    pub(crate) fn try_commit(&mut self, agent_metadata: AgentMetadata) -> Result<()> {
        self.state
            .register_spawned_thread(agent_metadata, self.parent_thread_id)?;
        if let Some(parent_thread_id) = self.parent_thread_id.take() {
            self.state
                .release_parent_spawn_reservation(parent_thread_id);
        }
        self.reserved_agent_path = None;
        self.active = false;
        Ok(())
    }
}

impl Drop for SpawnReservation {
    fn drop(&mut self) {
        if self.active {
            if let Some(parent_thread_id) = self.parent_thread_id.take() {
                self.state
                    .release_parent_spawn_reservation(parent_thread_id);
            }
            if let Some(agent_path) = self.reserved_agent_path.take() {
                self.state.release_reserved_agent_path(&agent_path);
            }
            self.state
                .capacity_updates
                .send_modify(|generation| *generation = generation.wrapping_add(1));
        }
    }
}
