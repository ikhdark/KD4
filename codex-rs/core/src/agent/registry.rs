mod reservations;

use reservations::parent_closing_error;

use codex_protocol::AgentPath;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

/// Owns agent identity and lifecycle registration for the shared session tree.
/// Execution and residency admission apply the session capacity separately.
pub(crate) struct AgentRegistry {
    active_agents: Mutex<ActiveAgents>,
    spawn_graph_revision: Option<Arc<std::sync::atomic::AtomicU64>>,
    pub(crate) resource_locks: super::resource_locks::AgentResourceLocks,
    capacity_updates: tokio::sync::watch::Sender<u64>,
    /// Latches on the first registered sub-agent and never clears.
    ///
    /// `has_live_agents` reflects the current graph, which empties when children
    /// finish. The agent tool surface is derived from this flag instead so those
    /// tool schemas — part of the cached prompt prefix — cannot be retracted and
    /// re-added as children come and go.
    ever_had_live_agents: AtomicBool,
}

impl Default for AgentRegistry {
    fn default() -> Self {
        Self {
            active_agents: Mutex::default(),
            spawn_graph_revision: None,
            resource_locks: Default::default(),
            capacity_updates: tokio::sync::watch::channel(0).0,
            ever_had_live_agents: AtomicBool::new(false),
        }
    }
}

#[derive(Default)]
struct ActiveAgents {
    agent_tree: HashMap<String, AgentMetadata>,
    // Residency is not lineage: keep the edge through cold/pathless intermediates.
    parents: HashMap<ThreadId, ThreadId>,
    // After an actual follow-up start, the branch must not be stopped via
    // creation provenance. Its new owner can stop the exact associated turn.
    followup_started: HashSet<ThreadId>,
    // At most the latest proposer per live parent. Do not retain the turn
    // after finalization or give late senders a way to recreate its authority.
    followup_turns: HashMap<ThreadId, (String, std::sync::Weak<super::control::FollowupTurn>)>,
    used_agent_nicknames: HashSet<String>,
    nickname_reset_count: usize,
    closing_threads: HashMap<ThreadId, usize>,
    cold_recovery_generations: HashMap<ThreadId, std::sync::Weak<()>>,
    parent_spawn_reservations: HashMap<ThreadId, usize>,
    // Mail is logical-agent state, not resident-runtime state. Reuse the existing
    // bounded queue and dedup owner instead of transferring messages on reload.
    input_queues: HashMap<ThreadId, Arc<crate::session::InputQueue>>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct AgentMetadata {
    pub(crate) agent_id: Option<ThreadId>,
    pub(crate) agent_path: Option<AgentPath>,
    pub(crate) agent_nickname: Option<String>,
    pub(crate) agent_role: Option<String>,
    pub(crate) last_task_message: Option<String>,
}

fn format_agent_nickname(name: &str, nickname_reset_count: usize) -> String {
    match nickname_reset_count {
        0 => name.to_string(),
        reset_count => {
            let value = reset_count + 1;
            let suffix = match value % 100 {
                11..=13 => "th",
                _ => match value % 10 {
                    1 => "st", // codespell:ignore
                    2 => "nd", // codespell:ignore
                    3 => "rd", // codespell:ignore
                    _ => "th", // codespell:ignore
                },
            };
            format!("{name} the {value}{suffix}")
        }
    }
}

fn session_depth(session_source: &SessionSource) -> i32 {
    match session_source {
        SessionSource::SubAgent(SubAgentSource::ThreadSpawn { depth, .. }) => *depth,
        SessionSource::SubAgent(_) => 0,
        _ => 0,
    }
}

pub(crate) fn next_thread_spawn_depth(session_source: &SessionSource) -> i32 {
    session_depth(session_source).saturating_add(1)
}

impl AgentRegistry {
    pub(crate) fn with_spawn_graph_revision(
        spawn_graph_revision: Option<Arc<std::sync::atomic::AtomicU64>>,
    ) -> Self {
        Self { spawn_graph_revision, ..Self::default() }
    }

    fn note_spawn_edge_change(&self) {
        if let Some(revision) = &self.spawn_graph_revision {
            revision.fetch_add(1, Ordering::Release);
        }
    }

    pub(crate) fn notify_execution_capacity_released(&self) {
        self.capacity_updates
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    pub(crate) fn release_spawned_thread(&self, thread_id: ThreadId) {
        let removed_counted_agent = {
            let mut active_agents = self
                .active_agents
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let removed_key = active_agents
                .agent_tree
                .iter()
                .find_map(|(key, metadata)| (metadata.agent_id == Some(thread_id)).then_some(key))
                .cloned();
            active_agents.input_queues.remove(&thread_id);
            active_agents.followup_turns.remove(&thread_id);
            if !active_agents.parents.contains_key(&thread_id) {
                active_agents.followup_started.remove(&thread_id);
            }
            let removed = removed_key
                .and_then(|key| active_agents.agent_tree.remove(key.as_str()))
                .is_some_and(|metadata| {
                    !metadata.agent_path.as_ref().is_some_and(AgentPath::is_root)
                });
            // Cold ancestors stay reachable, but explicitly closed leaf branches
            // must not retain one edge per historical spawn forever.
            let mut retired = thread_id;
            while !active_agents
                .agent_tree
                .values()
                .any(|agent| agent.agent_id == Some(retired))
                && !active_agents
                    .parents
                    .values()
                    .any(|parent| *parent == retired)
            {
                let Some(parent) = active_agents.parents.remove(&retired) else {
                    break;
                };
                self.note_spawn_edge_change();
                active_agents.followup_started.remove(&retired);
                retired = parent;
            }
            removed
        };
        if removed_counted_agent {
            self.capacity_updates
                .send_modify(|generation| *generation = generation.wrapping_add(1));
        }
    }

    pub(crate) fn register_root_thread(&self, thread_id: ThreadId) {
        let mut active_agents = self
            .active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        active_agents
            .agent_tree
            .entry(AgentPath::ROOT.to_string())
            .or_insert_with(|| AgentMetadata {
                agent_id: Some(thread_id),
                agent_path: Some(AgentPath::root()),
                ..Default::default()
            });
    }

    pub(crate) fn retained_input_queue(
        &self,
        id: ThreadId,
    ) -> Option<Arc<crate::session::InputQueue>> {
        self.active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .input_queues
            .get(&id)
            .cloned()
    }

    pub(crate) fn remember_input_queue(
        &self,
        id: ThreadId,
        queue: Arc<crate::session::InputQueue>,
    ) {
        self.active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .input_queues
            .entry(id)
            .or_insert(queue);
    }

    pub(crate) fn input_queue_for_delivery(
        &self,
        id: ThreadId,
    ) -> Option<Arc<crate::session::InputQueue>> {
        let active = self
            .active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if active.closing_threads.contains_key(&id)
            || !active
                .agent_tree
                .values()
                .any(|agent| agent.agent_id == Some(id))
        {
            return None;
        }
        active.input_queues.get(&id).cloned()
    }

    pub(crate) fn agent_id_for_path(&self, agent_path: &AgentPath) -> Option<ThreadId> {
        self.active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .agent_tree
            .get(agent_path.as_str())
            .and_then(|metadata| metadata.agent_id)
    }

    pub(crate) fn agent_metadata_for_thread(&self, thread_id: ThreadId) -> Option<AgentMetadata> {
        self.active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .agent_tree
            .values()
            .find(|metadata| metadata.agent_id == Some(thread_id))
            .cloned()
    }

    pub(crate) fn agent_metadata_for_threads(
        &self,
        thread_ids: &HashSet<ThreadId>,
    ) -> HashMap<ThreadId, AgentMetadata> {
        self.active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .agent_tree
            .values()
            .filter_map(|metadata| {
                let id = metadata.agent_id?;
                thread_ids.contains(&id).then(|| (id, metadata.clone()))
            })
            .collect()
    }

    pub(crate) fn live_agents(&self) -> Vec<AgentMetadata> {
        self.active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .agent_tree
            .values()
            .filter(|metadata| {
                metadata.agent_id.is_some()
                    && !metadata.agent_path.as_ref().is_some_and(AgentPath::is_root)
            })
            .cloned()
            .collect()
    }

    pub(crate) fn has_live_agents(&self) -> bool {
        self.active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .agent_tree
            .values()
            .any(|metadata| {
                metadata.agent_id.is_some()
                    && !metadata.agent_path.as_ref().is_some_and(AgentPath::is_root)
            })
    }

    /// Whether a sub-agent has ever been live in this session tree.
    ///
    /// Monotonic: once true it stays true for the life of the registry, so the
    /// agent tool surface derived from it stays byte-stable in the cached prefix.
    pub(crate) fn ever_had_live_agents(&self) -> bool {
        if self.ever_had_live_agents.load(Ordering::Acquire) {
            return true;
        }
        // Latch lazily too, so a tree whose children were registered by a path
        // other than `register_spawned_thread` (a resumed session, for example)
        // still reports the surface.
        if self.has_live_agents() {
            self.ever_had_live_agents.store(true, Ordering::Release);
            return true;
        }
        false
    }

    pub(crate) fn update_last_task_message(&self, thread_id: ThreadId, last_task_message: String) {
        let mut active_agents = self
            .active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(metadata) = active_agents
            .agent_tree
            .values_mut()
            .find(|metadata| metadata.agent_id == Some(thread_id))
        {
            metadata.last_task_message = Some(bounded_task_message(last_task_message));
        }
    }

    pub(crate) fn clear_last_task_message(&self, thread_id: ThreadId) {
        let mut active_agents = self
            .active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(metadata) = active_agents
            .agent_tree
            .values_mut()
            .find(|metadata| metadata.agent_id == Some(thread_id))
        {
            metadata.last_task_message = None;
        }
    }

    pub(crate) fn known_spawn_edges(&self) -> Vec<(ThreadId, ThreadId)> {
        self.active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .parents
            .iter()
            .map(|(child, parent)| (*parent, *child))
            .collect()
    }

    pub(crate) fn is_direct_spawn_child(&self, parent: ThreadId, child: ThreadId) -> bool {
        let agents = self.active_agents.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        agents.parents.get(&child) == Some(&parent)
    }

    pub(crate) fn record_followup_start(&self, parent: ThreadId, child: ThreadId) -> bool {
        let mut agents = self.active_agents.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if agents.parents.get(&child) != Some(&parent) {
            return false;
        }
        agents.followup_started.insert(child);
        true
    }

    pub(crate) fn remember_followup_turn(
        &self,
        parent: ThreadId,
        turn_id: &str,
        owner: &Arc<super::control::FollowupTurn>,
    ) {
        self.active_agents.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .followup_turns.insert(parent, (turn_id.to_owned(), Arc::downgrade(owner)));
    }

    pub(crate) fn followup_turn(&self, parent: ThreadId, turn_id: &str) -> Option<Arc<super::control::FollowupTurn>> {
        let agents = self.active_agents.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let (remembered, owner) = agents.followup_turns.get(&parent)?;
        (remembered == turn_id).then(|| owner.upgrade()).flatten()
    }

    pub(crate) fn has_followup_started(&self, child: ThreadId) -> bool {
        self.active_agents.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .followup_started.contains(&child)
    }

    pub(crate) fn followup_started_children(&self) -> HashSet<ThreadId> {
        self.active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .followup_started
            .clone()
    }

    pub(crate) fn is_closing_agent_or_parent(&self, child: ThreadId, parent: Option<ThreadId>) -> bool {
        let active = self.active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        active.closing_threads.contains_key(&child)
            || parent.is_some_and(|parent| active.closing_threads.contains_key(&parent))
    }

    pub(crate) fn begin_cold_agent_recovery(
        self: &Arc<Self>,
        parent: ThreadId,
        child: ThreadId,
    ) -> Result<ColdAgentRecovery> {
        if parent == child {
            return Err(CodexErr::InvalidRequest("cold agent cannot be its own parent".into()));
        }
        let mut active = self
            .active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if active.closing_threads.contains_key(&parent)
            || active.closing_threads.contains_key(&child)
        {
            return Err(parent_closing_error(parent));
        }
        let generations = [parent, child].map(|id| {
            let slot = active.cold_recovery_generations.entry(id).or_default();
            let generation = slot.upgrade().unwrap_or_else(|| {
                let generation = Arc::new(());
                *slot = Arc::downgrade(&generation);
                generation
            });
            (id, generation)
        });
        Ok(ColdAgentRecovery { state: Arc::clone(self), generations })
    }

    fn restore_cold_agent(
        &self,
        metadata: AgentMetadata,
        recovery: &ColdAgentRecovery,
    ) -> Result<()> {
        let [(parent, _), (child, _)] = &recovery.generations;
        let parent = *parent;
        let thread_id = metadata
            .agent_id
            .ok_or_else(|| CodexErr::Fatal("cold agent has no thread id".into()))?;
        if thread_id != *child {
            return Err(CodexErr::Fatal("cold recovery changed thread identity".into()));
        }
        let path = metadata
            .agent_path
            .as_ref()
            .ok_or_else(|| CodexErr::Fatal("cold agent has no path".into()))?
            .to_string();
        let mut active = self
            .active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if recovery.generations.iter().any(|(id, generation)| {
            !active.cold_recovery_generations
                .get(id)
                .is_some_and(|current| current.as_ptr() == Arc::as_ptr(generation))
        }) {
            return Err(parent_closing_error(parent));
        }
        if let Some(existing) = active.agent_tree.get(&path) {
            return if existing.agent_id == Some(thread_id) {
                Ok(())
            } else {
                Err(CodexErr::Fatal(
                    "cold agent path is owned by another thread".into(),
                ))
            };
        }
        if active
            .agent_tree
            .values()
            .any(|entry| entry.agent_id == Some(thread_id))
        {
            return Err(CodexErr::Fatal(
                "cold agent thread is registered at another path".into(),
            ));
        }
        if active.parents.insert(thread_id, parent) != Some(parent) {
            self.note_spawn_edge_change();
        }
        active.agent_tree.insert(path, metadata);
        self.ever_had_live_agents.store(true, Ordering::Release);
        Ok(())
    }

}

/// Pins the in-memory observation epoch, without holding a mutex during graph reads.
pub(crate) struct ColdAgentRecovery {
    state: Arc<AgentRegistry>,
    generations: [(ThreadId, Arc<()>); 2],
}

impl ColdAgentRecovery {
    pub(crate) fn restore(self, metadata: AgentMetadata) -> Result<()> {
        self.state.restore_cold_agent(metadata, &self)
    }
}

impl Drop for ColdAgentRecovery {
    fn drop(&mut self) {
        let mut active = self.state.active_agents
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (id, generation) in &self.generations {
            if active.cold_recovery_generations.get(id).is_some_and(|current| {
                current.as_ptr() == Arc::as_ptr(generation)
                    && Arc::strong_count(generation) == 1
            }) {
                active.cold_recovery_generations.remove(id);
            }
        }
    }
}

pub(crate) struct AgentTreeClosingGuard {
    state: Arc<AgentRegistry>,
    thread_ids: HashSet<ThreadId>,
}

pub(crate) struct SpawnReservation {
    state: Arc<AgentRegistry>,
    active: bool,
    reserved_agent_path: Option<AgentPath>,
    parent_thread_id: Option<ThreadId>,
}

// Display metadata is bounded independently of the authoritative delivered message.
const MAX_TASK_MESSAGE_BYTES: usize = 2_048;

#[derive(Default)]
pub(super) struct TaskMessagePreview(String);

impl std::fmt::Write for TaskMessagePreview {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        // Four lookahead bytes prove overflow without splitting a UTF-8 scalar.
        let remaining = (MAX_TASK_MESSAGE_BYTES + 4).saturating_sub(self.0.len());
        let mut end = text.len().min(remaining);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        self.0.push_str(&text[..end]);
        if end < text.len() || self.0.len() > MAX_TASK_MESSAGE_BYTES {
            Err(std::fmt::Error)
        } else {
            Ok(())
        }
    }
}

impl TaskMessagePreview {
    pub(super) fn finish(self) -> String {
        bounded_task_message(self.0)
    }
}

pub(super) fn bounded_task_message_from_text(text: &str) -> String {
    let mut preview = TaskMessagePreview::default();
    let _ = std::fmt::Write::write_str(&mut preview, text);
    preview.finish()
}

fn bounded_task_message(mut message: String) -> String {
    const SUFFIX: &str = "\n[truncated]";
    if message.len() > MAX_TASK_MESSAGE_BYTES {
        let mut end = MAX_TASK_MESSAGE_BYTES - SUFFIX.len();
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        message.truncate(end);
        message.push_str(SUFFIX);
        message.shrink_to_fit();
    }
    message
}

