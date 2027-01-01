//! The AgentControl handle: construction, tree scope, status lookup and reference resolution.

use crate::agent::AgentStatus;
use crate::agent::registry::AgentMetadata;
use crate::agent::registry::AgentRegistry;
use crate::agent::status::cold_agent_status_from_task;
use crate::agent::task_coordinator::AgentTaskCoordinator;
use crate::session::emit_subagent_session_started;
use crate::thread_manager::ResumeThreadWithHistoryOptions;
use crate::thread_manager::ThreadManagerState;
use codex_protocol::AgentPath;
use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::user_input::UserInput;
use codex_thread_store::ReadThreadParams;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Weak;
use tokio::sync::watch;
use tracing::warn;

pub(crate) use self::execution::AgentExecutionGuard;
pub use self::residency::IdleAgentUnload;
use self::execution::AgentExecutionLimiter;
use self::residency::V2Residency;
pub(crate) use communication::ANCESTOR_PROGRESS_REFUSAL;
pub(crate) use communication::MailboxTaskMessage;
pub(crate) use followup_wake::FollowupTurn;
pub(crate) use followup_wake::FollowupWake;
pub(crate) use listing::AgentReportIdentity;
pub(crate) use listing::AgentReportSnapshot;
pub(crate) use listing::ListedAgent;
pub(crate) use path_relations::agent_matches_prefix;
pub(crate) use path_relations::agent_parent;
pub(crate) use path_relations::is_ancestor_reference;
pub(crate) use path_relations::is_strict_descendant;
pub(crate) use spawn::ConsumedTypedSpawn;
pub(crate) use spawn::PreparedTypedSpawn;
pub(crate) use spawn::SpawnAgentOptions;
use path_relations::descendant_suffix;
use path_relations::paths_overlap;

pub(crate) const THREAD_MANAGER_DROPPED: &str = "thread manager dropped";
pub(crate) const AGENT_GRAPH_UNAVAILABLE: &str = "durable agent graph backend unavailable";
const FAILED_RUNTIME_RETIRING: &str =
    "failed agent runtime is still retiring; preserving registration and residency";

// Only thread-spawn workers participate in execution and residency admission.
fn is_thread_spawn(source: &SessionSource) -> bool {
    matches!(source, SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. }))
}

mod execution;
mod worker_traces;
pub(crate) mod completion;
mod shutdown;
mod residency;
mod spawn;
mod communication;
mod listing;
mod recovery;
mod typed_actor;
mod followup_wake;
mod path_relations;
mod upkeep;

#[derive(Clone, Debug)]
enum V2AgentLoadCompletion {
    Loading,
    Succeeded,
    CapacityExceeded { max_threads: usize },
    ThreadNotFound(ThreadId),
    Failed(Arc<str>),
    Cancelled,
}

pub(crate) enum AgentReferenceError {
    InvalidPath(String),
    NotFound(AgentPath),
    Rehydration(CodexErr),
}

/// A root's committed service tier. Unset selects the default tier.
pub(crate) type RootServiceTier = codex_async_utils::CurrentValue<Option<Arc<String>>>;

/// Control-plane handle for multi-agent operations.
/// `AgentControl` is held by each session (via `SessionServices`). It provides capability to
/// spawn new agents and the inter-agent communication layer.
/// An `AgentControl` instance is intended to be created at most once per root thread/session
/// tree. That same `AgentControl` is then shared with every sub-agent spawned from that root,
/// which keeps the registry scoped to that root thread rather than the entire `ThreadManager`.
#[derive(Clone)]
pub(crate) struct AgentControl {
    /// ID shared by the whole agent control session. This means every sub-agents from a common
    /// root share the same session ID.
    session_id: SessionId,
    /// Latest committed root preference, retained by the whole tree even when
    /// the root has no attached client. Unset is a real default-tier selection.
    root_service_tier: Arc<RootServiceTier>,
    /// Weak handle back to the global thread registry/state.
    /// This is `Weak` to avoid reference cycles and shadow persistence of the form
    /// `ThreadManagerState -> CodexThread -> Session -> SessionServices -> ThreadManagerState`.
    manager: Weak<ThreadManagerState>,
    state: Arc<AgentRegistry>,
    v2_residency: Arc<V2Residency>,
    v2_load_flights:
        Arc<std::sync::Mutex<HashMap<ThreadId, Arc<watch::Sender<V2AgentLoadCompletion>>>>>,
    shutdowns: Arc<shutdown::AgentShutdowns>,
    cold_recovery_targets: Arc<std::sync::Mutex<HashMap<ThreadId, (ThreadId, AgentPath)>>>,
    agent_execution_limiter: Arc<AgentExecutionLimiter>,
    upkeep: Arc<upkeep::Upkeep>,
    /// Durable typed-task state shared by the root thread and all of its sub-agents.
    task_coordinator: AgentTaskCoordinator,
    /// The root turn this agent was started under, before its own first turn.
    pub(crate) inherited_root_turn: Option<(String, String)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Occupation {
    /// Its turn runs, or starts as soon as a slot is free.
    Works,
    /// A message that starts a turn is there. That turn starts in a moment, or it could not be built.
    HasUntakenMessage,
}

impl AgentControl {
    /// Construct a new `AgentControl` that can spawn/message agents via the given manager state.
    pub(crate) fn new(manager: Weak<ThreadManagerState>, child_capacity: usize) -> Self {
        let revision = manager.upgrade().map(|state| Arc::clone(&state.spawn_graph_revision));
        Self {
            manager,
            state: Arc::new(AgentRegistry::with_spawn_graph_revision(revision)),
            session_id: Default::default(),
            root_service_tier: Default::default(),
            v2_residency: Default::default(),
            v2_load_flights: Default::default(),
            shutdowns: Default::default(),
            cold_recovery_targets: Default::default(),
            agent_execution_limiter: Arc::new(AgentExecutionLimiter::new(child_capacity)),
            upkeep: Default::default(),
            task_coordinator: Default::default(),
            inherited_root_turn: None,
        }
    }

    pub(crate) fn registry(&self) -> &Arc<AgentRegistry> {
        &self.state
    }

    pub(crate) fn with_session_id(mut self, session_id: SessionId) -> Self {
        self.session_id = session_id;
        if let Some(manager) = self.manager.upgrade() {
            self.root_service_tier = manager.root_service_tier_for_session(session_id);
        }
        self.task_coordinator
            .initialize_metric_capacity(self.agent_execution_limiter.max_threads());
        self
    }

    pub(crate) fn session_id(&self) -> SessionId {
        self.session_id
    }

    pub(crate) fn root_service_tier(&self) -> Option<String> {
        self.root_service_tier
            .load()
            .map(|tier| tier.as_ref().clone())
    }

    pub(crate) fn set_root_service_tier(&self, service_tier: Option<String>) {
        self.root_service_tier.store(service_tier.map(Arc::new));
    }

    pub(crate) fn task_coordinator(&self) -> &AgentTaskCoordinator {
        &self.task_coordinator
    }

    /// Whether this tree has ever had a live sub-agent.
    ///
    /// The tool surface uses this rather than the registry's live-graph view, so
    /// a graph that empties when children finish cannot retract tool schemas
    /// that sit in the cached prompt prefix. See
    /// [`AgentRegistry::ever_had_live_agents`].
    pub(crate) fn ever_had_live_agents(&self) -> bool {
        self.state.ever_had_live_agents()
    }

    /// Wait for the actual child loop before retiring its accounting identity.
    pub(crate) async fn wait_for_agent_termination(&self, agent_id: ThreadId) -> CodexResult<()> {
        let state = self.upgrade()?;
        match state.get_thread(agent_id).await {
            Ok(thread) => thread.wait_until_terminated().await,
            Err(CodexErr::ThreadNotFound(_)) => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }

    async fn handle_thread_request_result(
        &self,
        agent_id: ThreadId,
        state: &Arc<ThreadManagerState>,
        request: CodexResult<(Arc<crate::codex_thread::CodexThread>, CodexResult<String>)>,
    ) -> CodexResult<String> {
        let (expected_thread, result) = request?;
        if matches!(result, Err(CodexErr::InternalAgentDied)) {
            // A stream the event queue closed on a stalled consumer is not a
            // lost task: attribute it before this runtime is retired, while
            // the closed stream can still be identified.
            if let Some(reason) = expected_thread.delivery_incomplete_reason() {
                warn!(
                    event.name = "codex.event_channel.delivery_incomplete",
                    %agent_id,
                    reason,
                    "agent runtime ended after incomplete live delivery; its completed work remains in durable thread history"
                );
            }
            if Self::is_v2_resident_thread(&expected_thread) {
                let retirement = tokio::time::timeout(
                    residency::RESIDENCY_ACQUISITION_TIMEOUT,
                    expected_thread.retire_stopped_generation(),
                )
                .await;
                let detach_result = match retirement {
                    Ok(Ok(retirement)) => {
                        state
                            .remove_stopped_thread_if_same(
                                agent_id,
                                &expected_thread,
                                &retirement,
                                || {},
                            )
                            .await
                    }
                    Ok(Err(error)) => Err(error),
                    Err(_) => {
                        warn!(%agent_id, "{FAILED_RUNTIME_RETIRING}");
                        return result;
                    }
                };
                if let Err(error) = detach_result {
                    warn!(%agent_id, %error, "failed agent runtime retirement is unconfirmed; preserving registration and residency");
                }
                // V2 runtime death is a cold-residency transition, not a logical close.
                return result;
            }
            let drained = tokio::time::timeout(
                residency::RESIDENCY_ACQUISITION_TIMEOUT,
                async {
                    expected_thread.request_shutdown().await?;
                    expected_thread.wait_until_drained().await
                },
            ).await;
            if !matches!(drained, Ok(Ok(()))) {
                warn!(%agent_id, "{FAILED_RUNTIME_RETIRING}");
                return result;
            }
            state
                .remove_thread_if_same_with_cleanup(&agent_id, &expected_thread, || {})
                .await;
        }
        result
    }

    /// Fetch the last known status for `agent_id`, returning `NotFound` when unavailable.
    pub(crate) async fn get_status(&self, agent_id: ThreadId) -> AgentStatus {
        let Ok(state) = self.upgrade() else {
            // No agent available if upgrade fails.
            return AgentStatus::NotFound;
        };
        if let Ok(thread) = state.get_thread(agent_id).await {
            return thread.agent_status().await;
        }
        // Unloaded actors can retain a resumable attempt or a terminal receipt.
        let Some(path) = self
            .state
            .agent_metadata_for_thread(agent_id)
            .and_then(|metadata| metadata.agent_path)
        else {
            return AgentStatus::NotFound;
        };
        self.cold_agent_task(&path, agent_id)
            .await
            .as_ref()
            .and_then(cold_agent_status_from_task)
            .unwrap_or(AgentStatus::NotFound)
    }

    /// What this loaded agent does or is about to do. `None` when it has nothing to do.
    pub(crate) async fn occupation(&self, agent_id: ThreadId) -> Option<Occupation> {
        let thread = self.upgrade().ok()?.get_thread(agent_id).await.ok()?;
        let session = &thread.codex.session;
        if session.active_turn.lock().await.is_some() {
            return Some(Occupation::Works);
        }
        if !session.input_queue.has_pending_turn_start_work().await {
            return None;
        }
        // Only the wait for a slot tries again by itself.
        let waits_for_slot = session.pending_work_retry.load(std::sync::atomic::Ordering::Acquire);
        Some(if waits_for_slot { Occupation::Works } else { Occupation::HasUntakenMessage })
    }

    async fn cold_agent_task(
        &self,
        path: &AgentPath,
        thread_id: ThreadId,
    ) -> Option<codex_agent_task_store::AgentTask> {
        let coordinator = self.task_coordinator();
        let binding = coordinator.binding_for_agent_path(path)?;
        if binding.thread_id.as_deref() != Some(thread_id.to_string().as_str()) {
            return None;
        }
        // A zero general history tail still includes the exact current
        // terminal host observation (including any structured stop cause).
        let task = coordinator.get_agent_task(binding.assignment_id, Some(0)).await.ok()?;
        (task.current_attempt.attempt_id == binding.attempt_id).then_some(task)
    }

    pub(crate) fn register_session_root(
        &self,
        current_thread_id: ThreadId,
        current_parent_thread_id: Option<ThreadId>,
    ) {
        if current_parent_thread_id.is_none() {
            self.state.register_root_thread(current_thread_id);
        }
    }

    pub(crate) fn get_agent_metadata(&self, agent_id: ThreadId) -> Option<AgentMetadata> {
        self.state.agent_metadata_for_thread(agent_id)
    }

    pub(crate) fn get_agent_id_for_path(&self, path: &AgentPath) -> Option<ThreadId> {
        self.state.agent_id_for_path(path)
    }

    pub(crate) fn ensure_agent_known(&self, agent_id: ThreadId) -> CodexResult<AgentMetadata> {
        self.state
            .agent_metadata_for_thread(agent_id)
            .ok_or(CodexErr::ThreadNotFound(agent_id))
    }

    /// Tool-facing admission includes retained closed children, but never another root's UUID.
    ///
    /// Once the tree root is registered, an ID that names no live or stored thread
    /// returns `ThreadNotFound`: it cannot belong to another tree, so tools keep their
    /// not-found result for it.
    pub(crate) async fn ensure_agent_in_tree(&self, agent_id: ThreadId) -> CodexResult<()> {
        if self.state.agent_metadata_for_thread(agent_id).is_some() {
            return Ok(());
        }
        let denied = || {
            CodexErr::UnsupportedOperation(format!(
                "agent {agent_id} is not part of this session tree"
            ))
        };
        let root = self
            .state
            .agent_id_for_path(&AgentPath::root())
            .ok_or_else(denied)?;
        let state = self.upgrade()?;
        let mut current = agent_id;
        let mut seen = HashSet::new();
        while seen.insert(current) {
            if current == root || self.state.agent_metadata_for_thread(current).is_some() {
                return Ok(());
            }
            let stored = match state
                .read_stored_thread(ReadThreadParams {
                    thread_id: current,
                    include_archived: true,
                    include_history: false,
                })
                .await
            {
                Ok(stored) => stored,
                // A live but unstored thread has no verifiable lineage.
                Err(CodexErr::ThreadNotFound(_)) if current == agent_id => {
                    return Err(match state.get_thread(agent_id).await {
                        Ok(_) => denied(),
                        Err(_) => CodexErr::ThreadNotFound(agent_id),
                    });
                }
                Err(_) => return Err(denied()),
            };
            let parent = stored.parent_thread_id.ok_or_else(denied)?;
            if stored.source.parent_thread_id() != Some(parent) {
                return Err(denied());
            }
            current = parent;
        }
        Err(denied())
    }

    /// Runtime grants remain owned by the live root, not copied into child config.
    pub(crate) async fn root_session_for_permissions(
        &self,
        caller_thread_id: ThreadId,
    ) -> Option<Arc<crate::session::session::Session>> {
        let root_thread_id = ThreadId::from(self.session_id);
        if root_thread_id == caller_thread_id {
            return None;
        }
        let root = self.upgrade().ok()?.get_thread(root_thread_id).await.ok()?;
        Some(Arc::clone(&root.codex.session))
    }

    pub(crate) async fn resolve_agent_reference(
        &self,
        current_session_source: &SessionSource,
        agent_reference: &str,
    ) -> Result<ThreadId, AgentReferenceError> {
        let current_agent_path = current_session_source
            .get_agent_path()
            .unwrap_or_else(AgentPath::root);
        let agent_path = current_agent_path
            .resolve(agent_reference)
            .map_err(AgentReferenceError::InvalidPath)?;
        if let Some(thread_id) = self.state.agent_id_for_path(&agent_path) {
            return Ok(thread_id);
        }
        if let Some(binding) = self.task_coordinator().binding_for_agent_path(&agent_path)
            && let Some(thread_id) = binding
                .thread_id
                .as_deref()
                .and_then(|id| ThreadId::from_string(id).ok())
        {
            self.rehydrate_bound_agent(thread_id)
                .await
                .map_err(AgentReferenceError::Rehydration)?;
            return Ok(thread_id);
        }
        Err(AgentReferenceError::NotFound(agent_path))
    }

    pub(crate) async fn subscribe_status(
        &self,
        agent_id: ThreadId,
    ) -> CodexResult<watch::Receiver<AgentStatus>> {
        let state = self.upgrade()?;
        let thread = state.get_thread(agent_id).await?;
        Ok(thread.subscribe_status())
    }

    fn upgrade(&self) -> CodexResult<Arc<ThreadManagerState>> {
        self.manager
            .upgrade()
            .ok_or_else(|| CodexErr::UnsupportedOperation(THREAD_MANAGER_DROPPED.to_string()))
    }

    fn require_agent_graph(
        state: &ThreadManagerState,
    ) -> CodexResult<Arc<codex_state::StateRuntime>> {
        state
            .state_db()
            .ok_or_else(|| CodexErr::Fatal(AGENT_GRAPH_UNAVAILABLE.into()))
    }

}
