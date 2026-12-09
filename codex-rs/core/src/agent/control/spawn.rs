use super::residency::is_v2_resident_session_source;
use super::*;
use crate::context::ContextualUserFragment;
use crate::context::TaskCapsuleFragment;
use codex_agent_task_store::AgentTaskBindingDraft;
use codex_extension_api::ExtensionDataInit;
use tracing::Instrument;

const AGENT_NAMES: &str = include_str!("../agent_names.txt");
const V2_COLD_LOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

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
    residency_slot: Option<super::residency::V2ResidencySlot>,
    cleanup_admission: PendingSpawnCleanupAdmission,
}

impl std::fmt::Debug for PreparedTypedSpawn {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("PreparedTypedSpawn { .. }")
    }
}

/// Revalidated logical capacity consumed immediately before durable assignment creation.
pub(crate) struct ConsumedTypedSpawn {
    reservation: crate::agent::registry::SpawnReservation,
    session_source: SessionSource,
    agent_metadata: AgentMetadata,
    residency_slot: Option<super::residency::V2ResidencySlot>,
    cleanup_admission: PendingSpawnCleanupAdmission,
}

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
        Ok(ConsumedTypedSpawn {
            reservation: self.reservation,
            session_source: self.session_source,
            agent_metadata: self.agent_metadata,
            residency_slot: self.residency_slot,
            cleanup_admission: self.cleanup_admission,
        })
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
}

struct PendingSpawnCleanupJob {
    control: AgentControl,
    child_thread: Arc<crate::CodexThread>,
    child_thread_id: ThreadId,
    runtime: tokio::runtime::Handle,
    rollback_pending: bool,
    release_logical_identity: bool,
    _capacity: PendingSpawnCapacity,
    _permit: tokio::sync::SemaphorePermit<'static>,
}

enum PendingSpawnCleanupAction {
    Rollback {
        error: CodexErr,
        result: Option<tokio::sync::oneshot::Sender<CodexErr>>,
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
                PendingSpawnCleanupAction::Rollback { error: CodexErr::TurnAborted, result: None }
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
            let error = match cleanup {
                Ok(()) => error,
                Err(cleanup) => CodexErr::Fatal(format!(
                    "initial submission to spawned agent {} failed ({error}); cleanup was incomplete: {cleanup}",
                    job.child_thread_id,
                )),
            };
            if let Some(result) = result {
                let _ = result.send(error);
            } else if !matches!(error, CodexErr::TurnAborted) {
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
        residency_slot: Option<super::residency::V2ResidencySlot>,
        admission: PendingSpawnCleanupAdmission,
    ) -> Self {
        Self {
            control,
            child_thread,
            child_thread_id,
            admission: Some(admission),
            capacity: PendingSpawnCapacity {
                reservation,
                residency_slot,
            },
        }
    }

    async fn rollback(mut self, error: CodexErr) -> CodexErr {
        let (result, completion) = tokio::sync::oneshot::channel();
        self.dispatch(PendingSpawnCleanupAction::Rollback {
            error,
            result: Some(result),
        });
        completion.await.unwrap_or_else(|error| {
            CodexErr::Fatal(format!(
                "spawn rollback for {} did not report its result: {error}",
                self.child_thread_id,
            ))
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
            error: CodexErr::TurnAborted,
            result: None,
        });
    }
}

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

fn default_agent_nickname_list() -> Vec<&'static str> {
    AGENT_NAMES
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect()
}

pub(super) fn agent_nickname_candidates<'a>(config: &'a Config, role_name: Option<&str>) -> Vec<&'a str> {
    let role_name = role_name.unwrap_or(DEFAULT_ROLE_NAME);
    if let Some(candidates) =
        resolve_role_config(config, role_name).and_then(|role| role.nickname_candidates.as_ref())
    {
        return candidates.iter().map(String::as_str).collect();
    }

    default_agent_nickname_list()
}

impl AgentControl {
    /// Reserves all bounded logical capacity needed by a typed spawn before any durable
    /// assignment is created.
    pub(crate) async fn prepare_typed_spawn(
        &self,
        config: &Config,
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
        let role_name = agent_role.as_deref().ok_or_else(|| {
            CodexErr::InvalidRequest("typed assignments require an explicit role".to_string())
        })?;
        if !matches!(
            role_name,
            "architect" | "explorer" | "worker" | "reviewer" | "verifier" | "integrator"
        ) {
            return Err(CodexErr::InvalidRequest(format!(
                "unknown persisted task role {role_name:?}"
            )));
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
            agent_role,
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
                agent_role,
                ..
            }) => self.prepare_thread_spawn(
                &mut reservation,
                config,
                parent_thread_id,
                depth,
                agent_path,
                agent_role,
                /*preferred_agent_nickname*/ None,
            )?,
            _ => unreachable!("requested source was validated above"),
        };
        let residency_slot = Some(
            self.reserve_v2_residency_slot(&state, /*protected_thread_id*/ None)
                .await?,
        );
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
    ) -> CodexResult<LiveAgent> {
        Box::pin(self.launch_typed_spawn(config, payload, binding, options, prepared)).await
    }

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

    pub(super) async fn retire_cold_v2_agent(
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

    pub(super) async fn use_loaded_v2_agent_or_clear_stopped(
        &self,
        state: &Arc<ThreadManagerState>,
        thread_id: ThreadId,
    ) -> CodexResult<bool> {
        tokio::time::timeout(
            super::residency::RESIDENCY_ACQUISITION_TIMEOUT,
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




    async fn launch_typed_spawn(
        &self,
        mut config: Config,
        payload: String,
        mut binding: AgentTaskBindingDraft,
        mut options: SpawnAgentOptions,
        consumed: ConsumedTypedSpawn,
    ) -> CodexResult<LiveAgent> {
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
        let ConsumedTypedSpawn {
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
            )));
        }

        let graph = Self::require_agent_graph(&state)?;
        let notification_source = session_source.clone();
        let inheritance = SpawnAgentThreadInheritance {
            environments: match &options.captured_environments {
                Some(captured) => Some(captured.clone()),
                None => self.inherited_environments_for_source(&state, Some(&session_source)).await,
            },
            exec_policy: self
                .inherited_exec_policy_for_source(&state, Some(&session_source), &config)
                .await,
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
        let snapshot = crate::thread_manager::capture_inherited_user_instructions(
            parent, new_thread.thread.codex.session.user_instructions().await,
        )?;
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
        let has_residency_slot = pending_cleanup.capacity.residency_slot.is_some();
        let mut publish = |lease: Option<&crate::thread_manager::ThreadRegistryLease>| {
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
            if let Some(lease) = lease
                && let Some(slot) = pending_cleanup.capacity.residency_slot.take()
            {
                slot.commit(lease, new_thread.thread_id, &new_thread.thread);
            }
            CodexResult::Ok(execution_guard)
        };
        // Publish identity and its rooted lineage before delivering initial
        // input. Once admitted, a concurrent close can find and stop this
        // exact child; a parent already closing never receives new work.
        let published = state.with_current_thread_generation(
            new_thread.thread_id,
            &new_thread.thread,
            |lease| publish(has_residency_slot.then_some(lease)),
        ).await;
        let execution_guard = match published {
            Some(Ok(guard)) => guard,
            Some(Err(err)) => return Err(pending_cleanup.rollback(err).await),
            None => {
                // The old generation may have been replaced under the same
                // ID. Do not run ID-keyed rollback against the replacement.
                pending_cleanup.dispatch(PendingSpawnCleanupAction::ConfirmDetach);
                return Err(CodexErr::InvalidRequest(format!(
                    "agent {} stopped before spawn publication",
                    new_thread.thread_id
                )));
            }
        };

        let input = vec![UserInput::Text {
            text: TaskCapsuleFragment::new(payload).render(),
            text_elements: Vec::new(),
        }];
        let initial_submission_result = new_thread.thread
            .submit_with_preacquired_execution_guard(input.into(), execution_guard).await;
        if let Err(error) = initial_submission_result {
            return Err(pending_cleanup.rollback(error).await);
        }
        if let Some((turn, execution, at)) = &causal_spawn {
            turn.record_causal_agent("spawn", &new_thread.thread_id.to_string(), execution, *at);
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
