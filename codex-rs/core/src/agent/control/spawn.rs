mod cold_load;

use super::*;
use crate::session::PendingDelegation;
use crate::context::ContextualUserFragment;
use crate::context::TaskCapsuleFragment;
use codex_agent_task_store::AgentTaskBindingDraft;
use codex_extension_api::ExtensionDataInit;
use codex_turn_timing::CausalAgentKind;

const AGENT_NAMES: &str = include_str!("../agent_names.txt");

struct SpawnAgentThreadInheritance {
    environments: Option<TurnEnvironmentSnapshot>,
    exec_policy: Option<Arc<crate::exec_policy::ExecPolicyManager>>,
}

/// Logical capacity reserved before a durable typed assignment is prepared.
///
/// Each field is an RAII token backed by bounded in-memory state. No registry,
/// capacity, workspace, or database lock is retained while this value crosses
/// asynchronous worktree or task-store preparation. Dropping an unconsumed value
/// releases every reservation exactly once.
pub(crate) struct PreparedTypedSpawn {
    reservation: crate::agent::registry::SpawnReservation,
    session_source: SessionSource,
    agent_metadata: AgentMetadata,
    residency_slot: super::residency::V2ResidencySlot,
    cleanup_admission: PendingSpawnCleanupAdmission,
}

impl std::fmt::Debug for PreparedTypedSpawn {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PreparedTypedSpawn { .. }")
    }
}

/// Revalidated logical capacity consumed immediately before durable assignment creation.
pub(crate) struct ConsumedTypedSpawn(PreparedTypedSpawn);

impl PreparedTypedSpawn {
    fn consume(
        self,
        requested_source: &SessionSource,
        parent_thread_id: Option<ThreadId>,
    ) -> CodexResult<ConsumedTypedSpawn> {
        if !typed_spawn_sources_match(&self.session_source, requested_source) {
            return Err(CodexErr::InvalidRequest(
                "prepared typed spawn no longer matches the requested source".to_string(),
            ));
        }
        if !matches!(requested_source,
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn { parent_thread_id: source_parent, .. })
                if Some(*source_parent) == parent_thread_id)
        {
            return Err(CodexErr::InvalidRequest(
                "prepared typed spawn parent does not match the requested parent".to_string(),
            ));
        }
        Ok(ConsumedTypedSpawn(self))
    }
}

fn typed_spawn_sources_match(prepared: &SessionSource, requested: &SessionSource) -> bool {
    match (prepared, requested) {
        (
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: prepared_parent,
                depth: prepared_depth,
                agent_path: prepared_path,
                agent_role: prepared_role,
                ..
            }),
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id: requested_parent,
                depth: requested_depth,
                agent_path: requested_path,
                agent_role: requested_role,
                ..
            }),
        ) => {
            prepared_parent == requested_parent
                && prepared_depth == requested_depth
                && prepared_path == requested_path
                && prepared_role == requested_role
        }
        _ => false,
    }
}

// Before publication, capacity belongs to the created child even when its caller
// is cancelled. Foreground rollback and loop termination can finish before the
// accepted session owners drain.
struct PendingSpawnCapacity {
    reservation: Option<crate::agent::registry::SpawnReservation>,
    residency_slot: Option<super::residency::V2ResidencySlot>,
}

// Bound process-wide custody, including admitted spawns that have not yet
// exposed a child, queued rollback, and cleanup still waiting for retirement.
const MAX_ADMITTED_SPAWN_CLEANUPS: usize = 64;
static SPAWN_CLEANUP_ADMISSION: tokio::sync::Semaphore =
    tokio::sync::Semaphore::const_new(MAX_ADMITTED_SPAWN_CLEANUPS);
static SPAWN_CLEANUP_ROLLBACKS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(32);
static SPAWN_CLEANUP_RUNTIME: std::sync::Mutex<Option<tokio::runtime::Handle>> =
    std::sync::Mutex::new(None);

struct PendingSpawnCleanupAdmission {
    runtime: tokio::runtime::Handle,
    permit: tokio::sync::SemaphorePermit<'static>,
}

impl PendingSpawnCleanupAdmission {
    fn try_reserve() -> CodexResult<Self> {
        let permit = SPAWN_CLEANUP_ADMISSION.try_acquire().map_err(|_| {
            CodexErr::InvalidRequest(format!(
                "agent cleanup capacity is full ({MAX_ADMITTED_SPAWN_CLEANUPS} admitted); wait for an existing cleanup to retire"
            ))
        })?;
        let mut runtime = SPAWN_CLEANUP_RUNTIME
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let runtime = match runtime.as_ref() {
            Some(handle) => handle.clone(),
            None => {
                let handle = start_pending_spawn_cleanup_runtime()?;
                *runtime = Some(handle.clone());
                handle
            }
        };
        Ok(Self { runtime, permit })
    }
}

fn start_pending_spawn_cleanup_runtime() -> CodexResult<tokio::runtime::Handle> {
    let (ready_sender, ready_receiver) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("codex-spawn-cleanup".to_string())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = ready_sender.send(Err(error));
                    return;
                }
            };
            if ready_sender.send(Ok(runtime.handle().clone())).is_ok() {
                // Process-owned, not tied to the runtime that admitted the child.
                // Keep driving drains and closing-guard tasks even when idle.
                runtime.block_on(std::future::pending::<()>());
            }
        })
        .map_err(|error| CodexErr::Fatal(format!("failed to start agent spawn cleanup: {error}")))?;
    ready_receiver
        .recv()
        .map_err(|error| CodexErr::Fatal(format!("spawn cleanup startup was interrupted: {error}")))?
        .map_err(|error| CodexErr::Fatal(format!("failed to create spawn cleanup runtime: {error}")))
}

struct PendingSpawnCleanup {
    control: AgentControl,
    child_thread: Arc<crate::CodexThread>,
    child_thread_id: ThreadId,
    admission: Option<PendingSpawnCleanupAdmission>,
    capacity: PendingSpawnCapacity,
    pre_submission: Option<PendingDelegation>,
}

struct PendingSpawnCleanupJob {
    control: AgentControl,
    child_thread: Arc<crate::CodexThread>,
    child_thread_id: ThreadId,
    runtime: tokio::runtime::Handle,
    rollback_pending: bool,
    release_logical_identity: bool,
    pre_submission: Option<PendingDelegation>,
    _capacity: PendingSpawnCapacity,
    _permit: tokio::sync::SemaphorePermit<'static>,
}

// Only a confirmed refusal of the initial UserInput can release parent
// coverage for a bound worker. The same Fatal error variant can represent
// either a pre-submit failure or a lost rollback result.
pub(crate) enum TypedSpawnFailure {
    NotSubmitted(CodexErr),
    Unconfirmed(CodexErr),
}

impl From<CodexErr> for TypedSpawnFailure {
    fn from(error: CodexErr) -> Self {
        Self::Unconfirmed(error)
    }
}

impl TypedSpawnFailure {
    pub(crate) fn into_error(self) -> CodexErr {
        match self {
            Self::NotSubmitted(error) | Self::Unconfirmed(error) => error,
        }
    }
}

enum PendingSpawnCleanupAction {
    Rollback {
        error: Box<CodexErr>,
        result: Option<tokio::sync::oneshot::Sender<TypedSpawnFailure>>,
    },
    ConfirmDetach,
}

// The process-owned runtime carries the admitted charge through positive
// retirement. Even an unwound observer hands the exact job back to that owner.
struct PendingSpawnCleanupCustody(Option<PendingSpawnCleanupJob>);

impl Drop for PendingSpawnCleanupCustody {
    fn drop(&mut self) {
        if let Some(job) = self.0.take() {
            let runtime = job.runtime.clone();
            let action = if job.rollback_pending {
                PendingSpawnCleanupAction::Rollback { error: Box::new(CodexErr::TurnAborted), result: None }
            } else {
                PendingSpawnCleanupAction::ConfirmDetach
            };
            runtime.spawn(Box::pin(Self(Some(job)).run(action)));
        }
    }
}

impl PendingSpawnCleanupCustody {
    async fn run(mut self, action: PendingSpawnCleanupAction) {
        let Some(job) = self.0.as_mut() else {
            return;
        };
        if let PendingSpawnCleanupAction::Rollback { error, result } = action {
            let Ok(rollback) = SPAWN_CLEANUP_ROLLBACKS.acquire().await else {
                return;
            };
            let cleanup = match job.control.upgrade() {
                Ok(state) => job.control
                    .rollback_current_agent_tree(&state, job.child_thread_id, &job.child_thread)
                    .await,
                Err(error) => Err(error),
            };
            job.rollback_pending = false;
            drop(rollback);
            // The caller may have been cancelled after binding. A successful
            // rollback proves refusal only while the job owns pre-enqueue custody.
            let failure = match cleanup {
                Ok(()) => {
                    if let Some(coverage) = job.pre_submission.take()
                        && let Err(error) = coverage.refused().await
                    {
                        warn!(%error, "could not settle rolled-back spawn coverage");
                    }
                    TypedSpawnFailure::NotSubmitted(*error)
                }
                Err(cleanup) => TypedSpawnFailure::Unconfirmed(CodexErr::Fatal(format!(
                    "initial submission to spawned agent {} failed ({error}); cleanup was incomplete: {cleanup}",
                    job.child_thread_id,
                ))),
            };
            drop(job.pre_submission.take());
            if let Some(result) = result {
                let _ = result.send(failure);
            } else if let TypedSpawnFailure::Unconfirmed(error) = failure {
                warn!(child_thread_id = %job.child_thread_id, %error, "cancelled agent spawn cleanup was incomplete");
            }
        }
        let mut delay = std::time::Duration::from_secs(1);
        loop {
            let retirement = async {
                let receipt = job.child_thread.retire_stopped_generation().await?;
                AgentControl::confirm_stopped_v2_residency(&job.child_thread)?;
                if job.release_logical_identity && let Ok(state) = job.control.upgrade() {
                    state.remove_stopped_thread_if_same(
                        job.child_thread_id,
                        &job.child_thread,
                        &receipt,
                        || job.control.state.release_spawned_thread(job.child_thread_id),
                    ).await?;
                }
                CodexResult::Ok(())
            }.await;
            match retirement {
                Ok(()) => break,
                Err(error) => {
                    warn!(child_thread_id = %job.child_thread_id, %error,
                        "pending agent spawn retirement remains unconfirmed; custody retained for retry");
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(std::time::Duration::from_secs(30));
                }
            }
        }
        drop(self.0.take());
    }
}

impl PendingSpawnCleanup {
    fn new(
        control: AgentControl,
        child_thread: Arc<crate::CodexThread>,
        child_thread_id: ThreadId,
        reservation: Option<crate::agent::registry::SpawnReservation>,
        residency_slot: super::residency::V2ResidencySlot,
        admission: PendingSpawnCleanupAdmission,
    ) -> Self {
        Self {
            pre_submission: None,
            control,
            child_thread,
            child_thread_id,
            admission: Some(admission),
            capacity: PendingSpawnCapacity {
                reservation,
                residency_slot: Some(residency_slot),
            },
        }
    }

    async fn rollback(mut self, error: CodexErr) -> TypedSpawnFailure {
        let (result, completion) = tokio::sync::oneshot::channel();
        self.dispatch(PendingSpawnCleanupAction::Rollback {
            error: Box::new(error),
            result: Some(result),
        });
        completion.await.unwrap_or_else(|error| {
            TypedSpawnFailure::Unconfirmed(CodexErr::Fatal(format!(
                "spawn rollback for {} did not report its result: {error}",
                self.child_thread_id,
            )))
        })
    }

    fn dispatch(&mut self, action: PendingSpawnCleanupAction) {
        let Some(PendingSpawnCleanupAdmission { runtime, permit }) = self.admission.take() else {
            return;
        };
        let rollback_pending = matches!(action, PendingSpawnCleanupAction::Rollback { .. });
        let custody = PendingSpawnCleanupCustody(Some(PendingSpawnCleanupJob {
            control: self.control.clone(),
            child_thread: Arc::clone(&self.child_thread),
            child_thread_id: self.child_thread_id,
            runtime: runtime.clone(),
            rollback_pending,
            release_logical_identity: rollback_pending,
            pre_submission: self.pre_submission.take(),
            _capacity: PendingSpawnCapacity {
                reservation: self.capacity.reservation.take(),
                residency_slot: self.capacity.residency_slot.take(),
            },
            _permit: permit,
        }));
        // Spawn uses the process-owned runtime and does not depend on the
        // caller's runtime during Drop. Every submitted future is precharged.
        runtime.spawn(Box::pin(custody.run(action)));
    }

    fn disarm(&mut self) {
        self.admission = None;
    }
}

impl Drop for PendingSpawnCleanup {
    fn drop(&mut self) {
        self.dispatch(PendingSpawnCleanupAction::Rollback {
            error: Box::new(CodexErr::TurnAborted),
            result: None,
        });
    }
}

pub(super) fn default_agent_nickname_list() -> Vec<&'static str> {
    AGENT_NAMES
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect()
}

impl AgentControl {
    /// Reserves all bounded logical capacity needed by a typed spawn before any durable
    /// assignment is created.
    pub(crate) async fn prepare_typed_spawn(
        &self,
        session_source: SessionSource,
        parent_thread_id: Option<ThreadId>,
    ) -> CodexResult<PreparedTypedSpawn> {
        let SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id: source_parent_thread_id,
            depth,
            agent_path,
            agent_role,
            ..
        }) = session_source
        else {
            return Err(CodexErr::InvalidRequest(
                "typed assignments require a thread-spawn session source".to_string(),
            ));
        };
        if agent_role.is_some() {
            return Err(CodexErr::InvalidRequest(
                "new typed assignments do not accept an agent role".to_string(),
            ));
        }
        if parent_thread_id != Some(source_parent_thread_id) {
            return Err(CodexErr::InvalidRequest(
                "typed spawn parent changed during admission".to_string(),
            ));
        }
        let requested_source = SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
            parent_thread_id: source_parent_thread_id,
            depth,
            agent_path,
            agent_nickname: None,
            agent_role: None,
        });
        let state = self.upgrade()?;
        let cleanup_admission = PendingSpawnCleanupAdmission::try_reserve()?;
        self.check_execution_capacity(&requested_source)?;
        // V2 residency owns the configured resident limit. The registry token still reserves
        // identity/path state, but must not apply that same bound a second time.
        let mut reservation = self.state.reserve_spawn();
        let (prepared_source, agent_metadata) = match requested_source {
            SessionSource::SubAgent(SubAgentSource::ThreadSpawn {
                parent_thread_id,
                depth,
                agent_path,
                ..
            }) => self.prepare_thread_spawn(
                &mut reservation,
                parent_thread_id,
                depth,
                agent_path,
                /*preferred_agent_nickname*/ None,
            )?,
            _ => unreachable!("requested source was validated above"),
        };
        let residency_slot = self
            .reserve_v2_residency_slot(&state, /*protected_thread_id*/ None)
            .await?;
        Ok(PreparedTypedSpawn {
            reservation,
            session_source: prepared_source,
            agent_metadata,
            residency_slot,
            cleanup_admission,
        })
    }

    /// Atomically consumes and revalidates a prepared typed reservation immediately before the
    /// caller creates its durable assignment. The consumed value continues to own every logical
    /// capacity token until thread retention succeeds or the operation unwinds.
    pub(crate) fn consume_prepared_typed_spawn(
        &self,
        prepared: PreparedTypedSpawn,
        session_source: &SessionSource,
        parent_thread_id: Option<ThreadId>,
    ) -> CodexResult<ConsumedTypedSpawn> {
        let _manager = self.upgrade()?;
        prepared.consume(session_source, parent_thread_id)
    }


    pub(crate) async fn spawn_agent_with_prepared_typed_task_capsule(
        &self,
        config: Config,
        payload: String,
        binding: AgentTaskBindingDraft,
        options: SpawnAgentOptions,
        prepared: ConsumedTypedSpawn,
        coverage: PendingDelegation,
    ) -> Result<LiveAgent, TypedSpawnFailure> {
        Box::pin(self.launch_typed_spawn(config, payload, binding, options, prepared, coverage)).await
    }

    async fn launch_typed_spawn(
        &self,
        mut config: Config,
        payload: String,
        mut binding: AgentTaskBindingDraft,
        mut options: SpawnAgentOptions,
        ConsumedTypedSpawn(consumed): ConsumedTypedSpawn,
        mut coverage: PendingDelegation,
    ) -> Result<LiveAgent, TypedSpawnFailure> {
        let state = self.upgrade()?;
        let parent = consumed.session_source.parent_thread_id().ok_or_else(|| {
            CodexErr::InvalidRequest("task capsule launch requires a parent thread".into())
        })?;
        let mut child_control = self.clone();
        {
            let current = match state.get_thread(parent).await {
                Ok(thread) => {
                    let active = thread.codex.session.active_turn.lock().await;
                    active.as_ref().and_then(|active| active.task.as_ref()).map(|task| {
                        let turn = &task.turn_context;
                        options.parent_turn_id.get_or_insert_with(|| turn.sub_id.clone());
                        super::super::task_coordinator::ValidationTurnContext {
                            scope: turn.validation_root_turn.clone(),
                            mode: turn.validation_mode,
                            budget: Arc::clone(&turn.full_suite_budget),
                        }
                    })
                }
                Err(_) => None,
            };
            child_control.inherited_validation_context = current
                .or_else(|| self.inherited_validation_context.clone());
        }
        if let Some(validation) = child_control.inherited_validation_context.as_ref() {
            config.validation_mode = validation.mode;
        }
        let PreparedTypedSpawn {
            reservation,
            session_source,
            mut agent_metadata,
            residency_slot,
            cleanup_admission,
        } = consumed;
        let path = agent_metadata.agent_path.as_ref().map(ToString::to_string);
        if path.as_deref() != Some(binding.agent_path.as_str()) {
            return Err(CodexErr::InvalidRequest(format!(
                "typed task binding path {} does not match spawned agent path {}",
                binding.agent_path,
                path.as_deref().unwrap_or("<missing>")
            )).into());
        }

        let graph = Self::require_agent_graph(&state)?;
        let notification_source = session_source.clone();
        let inheritance = SpawnAgentThreadInheritance {
            environments: match &options.captured_environments {
                Some(captured) => Some(captured.clone()),
                None => self.inherited_environments_for_parent(&state, parent).await,
            },
            exec_policy: self.inherited_exec_policy_for_parent(&state, parent, &config).await,
        };

        // The admitted capsule starts with no conversation history. Parent
        // identity and capability roots describe lineage and authority.
        let parent_thread = state.get_thread(parent).await?;
        let mut extension_init = ExtensionDataInit::default();
        extension_init.insert(parent_thread.codex.session.services.selected_capability_roots.clone());
        drop(parent_thread);
        let new_thread = Box::pin(state.spawn_new_thread_with_source(
            config,
            child_control,
            session_source,
            Some(parent),
            /*thread_source*/ Some(ThreadSource::Subagent),
            /*metrics_service_name*/ None,
            inheritance.environments,
            inheritance.exec_policy,
            extension_init,
        ))
        .await?;
        let mut pending_cleanup = PendingSpawnCleanup::new(
            self.clone(),
            Arc::clone(&new_thread.thread),
            new_thread.thread_id,
            Some(reservation),
            residency_slot,
            cleanup_admission,
        );
        // Cold reattachment has no new dispatch. Only a fresh child transfers
        // pre-submission coverage to the rollback owner before binding.
        coverage.transfer_to_launch();
        pending_cleanup.pre_submission = Some(coverage);
        agent_metadata.agent_id = Some(new_thread.thread_id);

        if let Err(error) = graph
            .upsert_thread_spawn_edge(
                parent,
                new_thread.thread_id,
                codex_agent_graph_store::ThreadSpawnEdgeStatus::Open,
            )
            .await
        {
            return Err(pending_cleanup
                .rollback(CodexErr::Fatal(format!("failed to persist thread-spawn edge: {error}")))
                .await);
        }

        binding.thread_id = Some(new_thread.thread_id.to_string());
        if let Err(error) = self.task_coordinator().bind_agent_task(binding).await {
            return Err(pending_cleanup
                .rollback(CodexErr::Fatal(format!(
                    "failed to bind typed task before starting spawned agent: {error}"
                )))
                .await);
        }
        if let Some(agent_path) = agent_metadata.agent_path.clone() {
            self.start_typed_actor_heartbeat_watcher(
                agent_path,
                new_thread.thread_id,
                &new_thread.thread,
            );
        }

        if let Some(turn_id) = options.parent_turn_id.as_deref() {
            match graph.set_thread_spawn_turn_owner(parent, new_thread.thread_id, turn_id).await {
                Ok(true) => {}
                result => return Err(pending_cleanup.rollback(CodexErr::Fatal(format!(
                    "failed to retain child creation-turn ownership: {result:?}"
                ))).await),
            }
        }
        let snapshot = match crate::thread_manager::capture_inherited_user_instructions(
            parent, new_thread.thread.codex.session.user_instructions().await,
        ) {
            Ok(snapshot) => snapshot,
            Err(error) => return Err(pending_cleanup.rollback(error).await),
        };
        match graph.retain_thread_spawn_instruction_snapshot(parent, new_thread.thread_id, &snapshot).await {
            Ok(true) => {}
            result => return Err(pending_cleanup.rollback(CodexErr::Fatal(format!(
                "failed to retain child inherited instructions: {result:?}"
            ))).await),
        }

        let causal_spawn = crate::tools::tool_dispatch_trace::active_tool_dispatch_timing()
            .and_then(|timing| timing.turn_timing_state().map(|turn| {
                let at = turn.monotonic_offset_ms();
                (turn, timing.execution_id().0.clone(), at)
            }));
        agent_metadata.last_task_message = Some("TaskCapsuleV1".to_string());
        // Publish identity and its rooted lineage before delivering initial
        // input. Once admitted, a concurrent close can find and stop this
        // exact child; a parent already closing never receives new work.
        let published = state.with_current_thread_generation(
            new_thread.thread_id,
            &new_thread.thread,
            |lease| {
                let execution_guard = self.reserve_execution_capacity(&notification_source)?;
                #[expect(
                    clippy::expect_used,
                    reason = "PendingSpawnCleanup owns the reservation until this commit consumes it"
                )]
                let reservation = pending_cleanup
                    .capacity
                    .reservation
                    .as_mut()
                    .expect("created child retains its uncommitted spawn reservation");
                reservation.try_commit(agent_metadata.clone())?;
                drop(pending_cleanup.capacity.reservation.take());
                if let Some(slot) = pending_cleanup.capacity.residency_slot.take() {
                    slot.commit(lease, new_thread.thread_id, &new_thread.thread);
                }
                CodexResult::Ok(execution_guard)
            },
        ).await;
        let execution_guard = match published {
            Some(Ok(guard)) => guard,
            Some(Err(err)) => return Err(pending_cleanup.rollback(err).await),
            None => {
                // The old generation may have been replaced under the same
                // ID. Do not run ID-keyed rollback against the replacement.
                let refused = pending_cleanup.pre_submission.take();
                pending_cleanup.dispatch(PendingSpawnCleanupAction::ConfirmDetach);
                if let Some(coverage) = refused && let Err(error) = coverage.refused().await {
                    warn!(%error, "could not settle detached spawn coverage");
                }
                return Err(TypedSpawnFailure::NotSubmitted(CodexErr::InvalidRequest(format!(
                    "agent {} stopped before spawn publication",
                    new_thread.thread_id
                ))));
            }
        };

        let input = vec![UserInput::Text {
            text: TaskCapsuleFragment::new(payload).render(),
            text_elements: Vec::new(),
        }];
        // Initial UserInput has no mailbox ACK: successful enqueue and return
        // share a poll. Keep refusal custody across every pre-enqueue await.
        if let Err(error) = new_thread.thread
            .submit_with_preacquired_execution_guard(input.into(), execution_guard).await
        {
            return Err(pending_cleanup.rollback(error).await);
        }
        drop(pending_cleanup.pre_submission.take());
        if let Some((turn, execution, at)) = &causal_spawn {
            turn.record_causal_agent(
                CausalAgentKind::Spawn.as_str(),
                &new_thread.thread_id.to_string(),
                execution,
                *at,
            );
        }
        // Notify only after the initial work is queued and the child becomes path-addressable.
        state
            .notify_thread_created(new_thread.thread_id, &new_thread.thread)
            .await;

        if let SessionSource::SubAgent(
            subagent_source @ SubAgentSource::ThreadSpawn { parent_thread_id, .. },
        ) = &notification_source
        {
            let client_metadata = match state.get_thread(*parent_thread_id).await {
                Ok(parent_thread) => {
                    parent_thread
                        .codex
                        .session
                        .app_server_client_metadata()
                        .await
                }
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        parent_thread_id = %parent_thread_id,
                        "skipping subagent thread analytics: failed to load parent thread metadata"
                    );
                    crate::session::session::AppServerClientMetadata {
                        client_name: None,
                        client_version: None,
                    }
                }
            };
            let thread_config = new_thread.thread.codex.thread_config_snapshot().await;
            let parent_thread_id = thread_config.parent_thread_id;
            emit_subagent_session_started(
                &new_thread
                    .thread
                    .codex
                    .session
                    .services
                    .analytics_events_client,
                client_metadata,
                new_thread.thread.codex.session.session_id(),
                new_thread.thread_id,
                parent_thread_id,
                thread_config,
                subagent_source.clone(),
            );
        }
        // Metadata collection can still suspend after publication.
        // Retain rollback ownership until the completed result is handed back.
        pending_cleanup.disarm();
        Ok(LiveAgent {
            thread_id: new_thread.thread_id,
            metadata: agent_metadata,
        })
    }

}
