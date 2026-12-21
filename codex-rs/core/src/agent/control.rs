use crate::agent::AgentStatus;
use crate::agent::registry::AgentMetadata;
use crate::agent::registry::AgentRegistry;
use crate::agent::status::cold_agent_status_from_task;
use crate::agent::task_coordinator::AgentTaskCoordinator;
use crate::agent::task_coordinator::TypedFollowupAttempt;
use crate::codex_thread::ThreadConfigSnapshot;
use crate::config::Config;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::session::emit_subagent_session_started;
use crate::thread_manager::ResumeThreadWithHistoryOptions;
use crate::thread_manager::ThreadManagerState;
use codex_protocol::AgentPath;
use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use codex_protocol::protocol::InitialHistory;
use codex_protocol::protocol::InterAgentCommunication;
use codex_protocol::protocol::Op;
use codex_protocol::protocol::ResumedHistory;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::ThreadSource;
use codex_protocol::user_input::UserInput;
use codex_thread_store::ReadThreadParams;
use serde::Serialize;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Weak;
use tokio::sync::watch;
use tracing::warn;

pub(crate) use self::execution::AgentExecutionGuard;
use self::execution::AgentExecutionLimiter;
use self::residency::V2Residency;

const ROOT_LAST_TASK_MESSAGE: &str = "Main thread";
pub(crate) const ANCESTOR_PROGRESS_REFUSAL: &str = "Sub-agents report to ancestors only at the end. Finish with one final answer, including any blockers; the host delivers the terminal result automatically. This progress message was not queued.";

fn format_subagent_context_line(
    agent_reference: &str,
    agent_nickname: Option<&str>,
) -> String {
    match agent_nickname.filter(|nickname| !nickname.is_empty()) {
        Some(agent_nickname) => format!("- {agent_reference}: {agent_nickname}"),
        None => format!("- {agent_reference}"),
    }
}

/// Whether `reference` can only mean an ancestor of `author`: a parent or
/// root alias (`root` and `..` are reserved agent names), or an absolute path
/// above it.
pub(crate) fn is_ancestor_reference(author: &AgentPath, reference: &str) -> bool {
    let reference = reference.trim();
    let path = reference.trim_end_matches('/');
    matches!(reference, "parent" | "root" | ".." | "/")
        || (!path.is_empty() && is_strict_descendant(author.as_str(), path))
}

fn is_strict_descendant(path: &str, ancestor: &str) -> bool {
    path.strip_prefix(ancestor)
        .is_some_and(|suffix| suffix.starts_with('/'))
}

// Only thread-spawn workers participate in execution and residency admission.
fn is_thread_spawn(source: &SessionSource) -> bool {
    matches!(source, SessionSource::SubAgent(SubAgentSource::ThreadSpawn { .. }))
}

mod execution;
pub(crate) mod completion;
mod shutdown;
mod residency;
mod spawn;
mod communication;
mod listing;
mod recovery;
mod typed_actor;

#[derive(Clone, Debug, Default)]
pub(crate) struct SpawnAgentOptions {
    pub(crate) parent_turn_id: Option<String>,
    pub(crate) captured_environments: Option<TurnEnvironmentSnapshot>,
}

#[derive(Clone, Debug)]
pub(crate) struct LiveAgent {
    pub(crate) thread_id: ThreadId,
    pub(crate) metadata: AgentMetadata,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub(crate) struct ListedAgent {
    pub(crate) agent_name: String,
    pub(crate) agent_status: Arc<AgentStatus>,
    #[serde(skip)]
    pub(crate) cold_report_revision: Option<super::status::ColdAgentReportRevision>,
    pub(crate) last_task_message: Option<String>,
    pub(crate) runtime_loaded: bool,
}

pub(crate) enum AgentReportIdentity {
    // Loaded actors already own their immutable status snapshots.
    Loaded(std::sync::Weak<AgentStatus>),
    // Store the sealed outcome inputs, not the reconstructed report body.
    Cold(super::status::ColdAgentReportRevision),
}

impl AgentReportIdentity {
    pub(crate) fn matches(
        &self,
        current: &Arc<AgentStatus>,
        cold_revision: Option<&super::status::ColdAgentReportRevision>,
    ) -> bool {
        match self {
            Self::Loaded(previous) => previous.as_ptr() == Arc::as_ptr(current),
            Self::Cold(previous) => cold_revision == Some(previous),
        }
    }
}

pub(crate) struct AgentReportSnapshot {
    pub(crate) reports: Vec<(String, AgentReportIdentity)>,
    pub(crate) call_id: String,
    pub(crate) bytes: u64,
    pub(crate) sha256: String,
}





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
    root_service_tier: Arc<arc_swap::ArcSwapOption<String>>,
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
    /// Durable typed-task state shared by the root thread and all of its sub-agents.
    task_coordinator: AgentTaskCoordinator,
    pub(crate) inherited_validation_context: Option<super::task_coordinator::ValidationTurnContext>,
}

/// Ephemeral authority belonging to a single running parent turn. The lock
/// orders sealing against final child installation; it is never held over I/O.
#[derive(Debug, Default)]
pub(crate) struct FollowupTurn(std::sync::Mutex<FollowupTurnState>);

#[derive(Debug, Default)]
pub(crate) struct FollowupTurnState {
    sealed: bool,
    wakes: Vec<Weak<FollowupWake>>,
}

/// A scheduling lease, not part of the durable envelope. The parent
/// can revoke it even while the receiver is admitting or transferring mail.
#[derive(Debug)]
pub(crate) struct FollowupWake {
    owner: Option<Arc<FollowupTurn>>,
    registry: Weak<AgentRegistry>,
    parent: ThreadId,
    child: ThreadId,
    started_turn: std::sync::Mutex<Option<String>>,
}

/// Receiver-owned admission effects. An absent effect preserves the preview;
/// an effect with no preview explicitly clears it (including encrypted input).
pub(crate) struct MailboxTaskMessage {
    registry: Weak<AgentRegistry>,
    thread_id: ThreadId,
    preview: Option<String>,
    followup_wake: Option<Arc<FollowupWake>>,
    typed_followup: Option<(TypedFollowupAttempt, AgentTaskCoordinator)>,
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
            task_coordinator: Default::default(),
            inherited_validation_context: None,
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

    /// Supply the proven legacy resume fallback without sharing control or
    /// resource custody. Session initialization binds the routing tier later.
    pub(crate) fn restore_session_id(&mut self, session_id: SessionId) {
        self.session_id = session_id;
    }

    pub(crate) fn session_id(&self) -> SessionId {
        self.session_id
    }

    pub(crate) fn root_service_tier(&self) -> Option<String> {
        self.root_service_tier
            .load_full()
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
                        warn!(%agent_id, "failed agent runtime is still retiring; preserving registration and residency");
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
                warn!(%agent_id, "failed agent runtime is still retiring; preserving registration and residency");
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

    pub(crate) async fn get_agent_config_snapshot(
        &self,
        agent_id: ThreadId,
    ) -> Option<ThreadConfigSnapshot> {
        let Ok(state) = self.upgrade() else {
            return None;
        };
        let Ok(thread) = state.get_thread(agent_id).await else {
            return None;
        };
        Some(thread.config_snapshot().await)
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

    fn prepare_thread_spawn(
        &self,
        reservation: &mut crate::agent::registry::SpawnReservation,
        parent_thread_id: ThreadId,
        depth: i32,
        agent_path: Option<AgentPath>,
        preferred_agent_nickname: Option<String>,
    ) -> CodexResult<(SessionSource, AgentMetadata)> {
        if depth == 1 {
            self.state.register_root_thread(parent_thread_id);
        }
        reservation.reserve_parent_thread(parent_thread_id)?;
        if let Some(agent_path) = agent_path.as_ref() {
            reservation.reserve_agent_path(agent_path)?;
        }
        let candidate_names = if preferred_agent_nickname.is_some() {
            Vec::new()
        } else {
            spawn::default_agent_nickname_list()
        };
        let agent_nickname = Some(reservation.reserve_agent_nickname_with_preference(
            &candidate_names,
            preferred_agent_nickname.as_deref(),
        )?);
        let session_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id,
            depth,
            agent_path: agent_path.clone(),
            agent_nickname: agent_nickname.clone(),
            agent_role: None,
        });
        let agent_metadata = AgentMetadata {
            agent_id: None,
            agent_path,
            agent_nickname,
            agent_role: None,
            last_task_message: None,
        };
        Ok((session_source, agent_metadata))
    }

    fn upgrade(&self) -> CodexResult<Arc<ThreadManagerState>> {
        self.manager
            .upgrade()
            .ok_or_else(|| CodexErr::UnsupportedOperation("thread manager dropped".to_string()))
    }

    async fn inherited_environments_for_source(
        &self,
        state: &Arc<ThreadManagerState>,
        session_source: Option<&SessionSource>,
    ) -> Option<TurnEnvironmentSnapshot> {
        let Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id, ..
        })) = session_source
        else {
            return None;
        };

        let parent_thread = state.get_thread(*parent_thread_id).await.ok()?;
        Some(
            parent_thread
                .codex
                .session
                .services
                .turn_environments
                .snapshot()
                .await,
        )
    }

    async fn inherited_exec_policy_for_source(
        &self,
        state: &Arc<ThreadManagerState>,
        session_source: Option<&SessionSource>,
        child_config: &Config,
    ) -> Option<Arc<crate::exec_policy::ExecPolicyManager>> {
        let Some(SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id, ..
        })) = session_source
        else {
            return None;
        };

        let parent_thread = state.get_thread(*parent_thread_id).await.ok()?;
        let parent_config = parent_thread.codex.session.get_config().await;
        if !crate::exec_policy::child_uses_parent_exec_policy(&parent_config, child_config) {
            return None;
        }

        Some(Arc::clone(
            &parent_thread.codex.session.services.exec_policy,
        ))
    }

    async fn open_thread_spawn_children(
        &self,
        parent_thread_id: ThreadId,
    ) -> CodexResult<Vec<(ThreadId, AgentMetadata)>> {
        let mut children_by_parent = self
            .live_thread_spawn_children(Some(parent_thread_id))
            .await?;
        Ok(children_by_parent
            .remove(&parent_thread_id)
            .unwrap_or_default())
    }

    async fn live_thread_spawn_children(
        &self,
        requested_parent: Option<ThreadId>,
    ) -> CodexResult<HashMap<ThreadId, Vec<(ThreadId, AgentMetadata)>>> {
        let state = self.upgrade()?;
        let mut children_by_parent = HashMap::<ThreadId, Vec<(ThreadId, AgentMetadata)>>::new();

        let mut edges = state
            .list_live_thread_spawn_edges()
            .await
            .into_iter()
            .collect::<HashSet<_>>();
        edges.extend(self.state.known_spawn_edges());
        let edges = edges
            .into_iter()
            .filter(|(parent, _)| requested_parent.is_none_or(|requested| requested == *parent))
            .collect::<Vec<_>>();
        let child_ids = edges.iter().map(|(_, child)| *child).collect();
        let mut metadata = self.state.agent_metadata_for_threads(&child_ids);
        for (parent_thread_id, child_thread_id) in edges {
            children_by_parent
                .entry(parent_thread_id)
                .or_default()
                .push((
                    child_thread_id,
                    metadata.remove(&child_thread_id).unwrap_or(AgentMetadata {
                        agent_id: Some(child_thread_id),
                        ..Default::default()
                    }),
                ));
        }

        for children in children_by_parent.values_mut() {
            children.sort_by(|left, right| {
                left.1
                    .agent_path
                    .as_deref()
                    .unwrap_or_default()
                    .cmp(right.1.agent_path.as_deref().unwrap_or_default())
                    .then_with(|| left.0.to_string().cmp(&right.0.to_string()))
            });
        }

        Ok(children_by_parent)
    }

    fn require_agent_graph(
        state: &ThreadManagerState,
    ) -> CodexResult<Arc<dyn codex_agent_graph_store::AgentGraphStore>> {
        state
            .agent_graph_store()
            .ok_or_else(|| CodexErr::Fatal("durable agent graph backend unavailable".into()))
    }

    async fn live_thread_spawn_descendants(
        &self,
        root_thread_id: ThreadId,
    ) -> CodexResult<Vec<ThreadId>> {
        Ok(self
            .upgrade()?
            .reconciled_agent_subtree(root_thread_id, Some(&self.state))
            .await?
            .into_iter()
            .skip(1)
            .collect())
    }
}

fn paths_overlap(left: &AgentPath, right: &AgentPath) -> bool {
    agent_matches_prefix(Some(left), right) || agent_matches_prefix(Some(right), left)
}

fn agent_matches_prefix(agent_path: Option<&AgentPath>, prefix: &AgentPath) -> bool {
    if prefix.is_root() {
        return true;
    }

    agent_path.is_some_and(|agent_path| {
        agent_path == prefix || is_strict_descendant(agent_path.as_str(), prefix.as_str())
    })
}
