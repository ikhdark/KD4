use super::AgentControl;
use crate::agent::AgentStatus;
use crate::codex_thread::CodexThread;
use crate::codex_thread::StoppedThreadRetirement;
use crate::thread_manager::ThreadManagerState;
use crate::thread_manager::ThreadRegistryLease;
use crate::thread_manager::V2ResidencyOwner;
use crate::thread_manager::V2ResidencyRegistration;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::Weak;
use std::time::Duration;
use tokio::sync::OwnedRwLockWriteGuard;
use tokio::sync::oneshot;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio::time::timeout;
use tokio::time::timeout_at;
use tracing::warn;

const RESIDENCY_MATERIALIZE_TIMEOUT: Duration = Duration::from_secs(30);
const RESIDENCY_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const RESIDENCY_ACQUISITION_TIMEOUT: Duration = Duration::from_secs(60);
// Idle residents beyond the execution limit are a reload cache only: active
// turns stay bounded by the execution limiter. This fixed ceiling on the extra
// idle residents is a chosen constant, not a measured memory budget.
const RESIDENT_IDLE_HEADROOM_MAX: usize = 8;
// A sender loads or touches its agent before it submits, so a recent use can still have a
// follow-up on the way. An idle unload leaves such an agent alone.
const RECENT_USE_WINDOW: Duration = Duration::from_secs(60);

/// As many idle residents again as there are execution slots, up to the ceiling.
fn resident_capacity(execution_capacity: usize) -> usize {
    execution_capacity.saturating_add(execution_capacity.min(RESIDENT_IDLE_HEADROOM_MAX))
}

#[derive(Default)]
pub(super) struct V2Residency {
    state: Mutex<V2ResidencyState>,
}

#[derive(Default)]
struct V2ResidencyState {
    residents: VecDeque<ResidentGeneration>,
    pending_slots: usize,
    evicting: HashMap<ThreadId, EvictingGeneration>,
}

#[derive(Clone)]
struct ResidentGeneration {
    thread_id: ThreadId,
    thread: Weak<CodexThread>,
    last_used: Instant,
    _registration: V2ResidencyRegistration,
}

impl ResidentGeneration {
    fn matches(&self, thread: &Arc<CodexThread>) -> bool {
        self.thread.ptr_eq(&Arc::downgrade(thread))
    }
}

struct EvictingGeneration {
    resident: ResidentGeneration,
    completion: Arc<watch::Sender<bool>>,
}

pub(super) struct V2ResidencySlot {
    residency: Arc<V2Residency>,
    active: bool,
}

struct V2EvictionClaim {
    residency: Arc<V2Residency>,
    resident: ResidentGeneration,
    completion: Arc<watch::Sender<bool>>,
    active: bool,
}

/// What happened when the host asked to unload an idle agent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IdleAgentUnload {
    /// The agent is in use, still owns work, or is already being retired by another owner.
    Kept,
    Unloaded,
    /// No residency holds this runtime, so its host retires it.
    NotResident,
}

enum IdleClaim {
    Claimed(V2EvictionClaim),
    InUse,
    NotResident,
}

enum UnloadOneResult {
    Reserved(V2ResidencySlot),
    WaitingForLateShutdown,
    Retry,
    Unavailable,
}

enum EvictionPreparation {
    Ready(Arc<CodexThread>, OwnedRwLockWriteGuard<()>),
    Stale,
    Unavailable,
}

enum CompletedUnloadResult {
    Reserved(V2ResidencySlot),
    Retry,
}

enum EvictionDisposition {
    ConvertToPending,
    RestoreResident,
    Discard,
}

impl V2ResidencySlot {
    pub(super) fn commit(
        mut self,
        lease: &ThreadRegistryLease,
        thread_id: ThreadId,
        thread: &Arc<CodexThread>,
    ) {
        let resident = self.residency.register_generation(lease, thread_id, thread);
        self.residency.commit_slot(resident);
        self.active = false;
    }
}

impl Drop for V2ResidencySlot {
    fn drop(&mut self) {
        if self.active {
            self.residency.release_pending_slot();
        }
    }
}

impl AgentControl {
    pub(super) async fn reserve_v2_residency_slot(
        &self,
        state: &Arc<ThreadManagerState>,
        protected_thread_id: Option<ThreadId>,
    ) -> CodexResult<V2ResidencySlot> {
        let execution_capacity = self.agent_execution_limiter.max_threads();
        Arc::clone(&self.v2_residency)
            .reserve_slot(state, resident_capacity(execution_capacity), protected_thread_id)
            .await
            .map_err(|error| match error {
                // Report the configured execution limit, as before.
                CodexErr::AgentLimitReached { .. } => CodexErr::AgentLimitReached {
                    max_threads: execution_capacity,
                },
                error => error,
            })
    }

    pub(super) async fn touch_loaded_v2_residency(
        &self,
        state: &Arc<ThreadManagerState>,
        thread_id: ThreadId,
        thread: &Arc<CodexThread>,
    ) -> bool {
        if !is_resident_candidate(thread) {
            return true;
        }
        let Some(completion) = state
            .with_current_thread_generation(thread_id, thread, |lease| {
                let resident = self.v2_residency.register_generation(lease, thread_id, thread);
                self.v2_residency.touch_or_watch_eviction(resident)
            })
            .await
        else {
            return false;
        };
        let Some(mut completion) = completion else {
            return true;
        };
        let completed = *completion.borrow_and_update();
        if !completed {
            let _ = completion.changed().await;
        }
        false
    }

    pub(crate) fn holds_resident(&self, thread: &Arc<CodexThread>) -> bool {
        self.v2_residency
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .holds(thread)
    }

    /// Unload this exact agent if it is idle and owns no work. Uses the claim, input pin and
    /// retirement of a capacity eviction, so a follow-up waits for it and then reloads the agent.
    pub(crate) async fn unload_idle_agent(
        &self,
        thread_id: ThreadId,
        thread: &Arc<CodexThread>,
    ) -> IdleAgentUnload {
        let Ok(manager) = self.upgrade() else {
            return IdleAgentUnload::NotResident;
        };
        let claim = match self.v2_residency.claim_idle(thread_id, thread) {
            IdleClaim::Claimed(claim) => claim,
            IdleClaim::InUse => return IdleAgentUnload::Kept,
            IdleClaim::NotResident => return IdleAgentUnload::NotResident,
        };
        // Dropping the claim restores the resident, so every early return keeps the agent.
        let deadline = Instant::now() + RESIDENCY_ACQUISITION_TIMEOUT;
        let preparation = timeout_at(deadline, async {
            match self.v2_residency.prepare_eviction(&manager, &claim, deadline).await {
                EvictionPreparation::Ready(thread, pin) => {
                    (!self.owns_unfinished_work(thread_id, &thread).await).then_some((thread, pin))
                }
                EvictionPreparation::Stale | EvictionPreparation::Unavailable => None,
            }
        })
        .await;
        let Ok(Some((thread, residency_pin))) = preparation else {
            return IdleAgentUnload::Kept;
        };
        match retire_claimed_resident(&manager, thread, residency_pin, claim).await {
            // No new agent takes this slot; dropping it releases the charge.
            Ok(CompletedUnloadResult::Reserved(slot)) => {
                drop(slot);
                IdleAgentUnload::Unloaded
            }
            Ok(CompletedUnloadResult::Retry) | Err(_) => IdleAgentUnload::Kept,
        }
    }

    /// Work that a capacity eviction does not look for, but that must survive when nothing
    /// needs the slot: mail, running commands, an open attempt and running children.
    async fn owns_unfinished_work(&self, thread_id: ThreadId, thread: &CodexThread) -> bool {
        let session = &thread.codex.session;
        if session.input_queue.has_pending_mailbox_items().await
            || !session.list_background_terminals().await.is_empty()
        {
            return true;
        }
        let binding = self
            .state
            .agent_metadata_for_thread(thread_id)
            .and_then(|metadata| metadata.agent_path)
            .and_then(|path| self.task_coordinator().binding_for_agent_path(&path));
        if let Some(binding) = binding {
            match self.task_coordinator().get_agent_task_authorization(binding.assignment_id).await {
                Ok(task) if task.current_attempt.state.is_terminal() => {}
                // An unreadable task is no proof that its receipt was sealed.
                Ok(_) | Err(_) => return true,
            }
        }
        for (parent, child) in self.state.known_spawn_edges() {
            if parent == thread_id && !matches!(self.spawn_child_running(child).await, Ok(false)) {
                return true;
            }
        }
        false
    }

    pub(crate) fn is_v2_resident_thread(thread: &CodexThread) -> bool {
        is_resident_candidate(thread)
    }

    // Call after observing the exact generation's stopped-thread retirement.
    // Nonresident callers keep their existing orderly-drain contract.
    pub(crate) fn confirm_stopped_v2_residency(thread: &CodexThread) -> CodexResult<()> {
        if !is_resident_candidate(thread) {
            return Ok(());
        }
        let session = &thread.codex.session;
        let retirement = session
            .persistence_retirement_result
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if !session.terminal_tasks.is_closed()
            || !session.persistence_tasks.is_closed()
            || !matches!(retirement, Some(Ok(())))
        {
            return Err(CodexErr::Fatal(
                "stopped resident agent has no confirmed persistence retirement".into(),
            ));
        }
        let durability = session.rollout_durability_error.try_lock().map_err(|_| {
            CodexErr::Fatal("stopped resident agent's durable rollout barrier is pending".into())
        })?;
        if let Some(error) = durability.as_ref() {
            return Err(CodexErr::Fatal(format!(
                "stopped resident agent's durable rollout barrier failed: {error}"
            )));
        }
        Ok(())
    }
}

impl V2Residency {
    async fn reserve_slot(
        self: Arc<Self>,
        manager: &Arc<ThreadManagerState>,
        capacity: usize,
        protected_thread_id: Option<ThreadId>,
    ) -> CodexResult<V2ResidencySlot> {
        if capacity == 0 {
            return Err(CodexErr::AgentLimitReached {
                max_threads: capacity,
            });
        }
        let deadline = Instant::now() + RESIDENCY_ACQUISITION_TIMEOUT;
        let result = timeout_at(deadline, async {
            let mut attempted = HashSet::new();
            let mut deferred = HashSet::new();
            let mut retrying_deferred = false;
            loop {
                if Instant::now() >= deadline {
                    return Err(residency_acquisition_timeout());
                }
                if let Some(slot) = self.try_reserve_pending_slot(capacity, deadline) {
                    return Ok(slot);
                }
                match self
                    .try_unload_one_resident(
                        manager,
                        protected_thread_id,
                        &mut attempted,
                        (!retrying_deferred).then_some(&mut deferred),
                        deadline,
                    )
                    .await
                {
                    UnloadOneResult::Reserved(slot) => {
                        // The confirmed eviction atomically transferred its charge.
                        // Under a lowered cap, release surplus charges and keep
                        // reclaiming under the same deadline until the slot fits.
                        let state = self
                            .state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        let fits = state.charged_slots() <= capacity;
                        drop(state);
                        if fits {
                            return Ok(slot);
                        }
                        drop(slot);
                    }
                    UnloadOneResult::WaitingForLateShutdown => {
                        // The detached cleanup still owns its charge; reserve only
                        // if a separate release made space (or cleanup just finished).
                        return self.try_reserve_pending_slot(capacity, deadline).ok_or(
                            CodexErr::AgentLimitReached {
                                max_threads: capacity,
                            },
                        );
                    }
                    UnloadOneResult::Retry => {}
                    UnloadOneResult::Unavailable => {
                        // A pending slot or resident may have been released during
                        // the scan. Recheck atomically before returning capacity.
                        if let Some(slot) = self.try_reserve_pending_slot(capacity, deadline) {
                            return Ok(slot);
                        }
                        if deferred.is_empty() {
                            return Err(CodexErr::AgentLimitReached {
                                max_threads: capacity,
                            });
                        }
                        // All other candidates had a chance. If time remains, retry
                        // only the candidates deferred by the first pass's fair share.
                        for thread_id in deferred.drain() {
                            attempted.remove(&thread_id);
                        }
                        retrying_deferred = true;
                    }
                }
            }
        })
        .await;
        if Instant::now() >= deadline {
            return Err(residency_acquisition_timeout());
        }
        result.map_err(|_| residency_acquisition_timeout())?
    }

    fn try_reserve_pending_slot(
        self: &Arc<Self>,
        capacity: usize,
        deadline: Instant,
    ) -> Option<V2ResidencySlot> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.charged_slots() >= capacity {
            return None;
        }
        if Instant::now() >= deadline {
            return None;
        }
        state.pending_slots += 1;
        Some(V2ResidencySlot {
            residency: Arc::clone(self),
            active: true,
        })
    }

    async fn try_unload_one_resident(
        self: &Arc<Self>,
        manager: &Arc<ThreadManagerState>,
        protected_thread_id: Option<ThreadId>,
        attempted: &mut HashSet<ThreadId>,
        mut deferred: Option<&mut HashSet<ThreadId>>,
        deadline: Instant,
    ) -> UnloadOneResult {
        let candidates_to_scan = self.candidate_count(protected_thread_id, attempted);
        for remaining in (1..=candidates_to_scan).rev() {
            if Instant::now() >= deadline {
                return UnloadOneResult::Retry;
            }
            let Some(claim) = self.claim_lru_candidate(protected_thread_id, attempted, deadline)
            else {
                return UnloadOneResult::Unavailable;
            };
            let candidate_thread_id = claim.resident.thread_id;
            attempted.insert(candidate_thread_id);

            // Share the reversible preparation budget among the remaining
            // candidates, including on the deferred pass. Leave one share for
            // that pass when a candidate already yielded on the first pass.
            let now = Instant::now();
            let reserve_for_deferred = deferred
                .as_ref()
                .is_some_and(|deferred| !deferred.is_empty());
            let shares = remaining.saturating_add(usize::from(reserve_for_deferred));
            let shares = u32::try_from(shares).unwrap_or(u32::MAX);
            let preparation_deadline = now + deadline.saturating_duration_since(now) / shares;
            let preparation = timeout_at(
                preparation_deadline,
                self.prepare_eviction(manager, &claim, deadline),
            )
            .await;
            let (candidate_thread, residency_pin) = match preparation {
                Ok(EvictionPreparation::Ready(thread, pin))
                    if Instant::now() < preparation_deadline =>
                {
                    (thread, pin)
                }
                Ok(EvictionPreparation::Stale) => return UnloadOneResult::Retry,
                Ok(EvictionPreparation::Unavailable) => {
                    claim.restore();
                    continue;
                }
                Ok(EvictionPreparation::Ready(_, _)) | Err(_) => {
                    if preparation_deadline < deadline
                        && let Some(deferred) = deferred.as_mut()
                    {
                        deferred.insert(candidate_thread_id);
                    }
                    claim.restore();
                    continue;
                }
            };
            if Instant::now() >= deadline {
                return UnloadOneResult::Retry;
            }
            let mut completion_rx =
                retire_claimed_resident(manager, candidate_thread, residency_pin, claim);
            return match timeout(RESIDENCY_SHUTDOWN_TIMEOUT, &mut completion_rx).await {
                Ok(Ok(CompletedUnloadResult::Reserved(slot))) => UnloadOneResult::Reserved(slot),
                Ok(Ok(CompletedUnloadResult::Retry)) | Ok(Err(_)) => UnloadOneResult::Retry,
                Err(_) => {
                    warn!(
                        "timed out shutting down v2 resident thread {candidate_thread_id}; cleanup retains occupancy"
                    );
                    UnloadOneResult::WaitingForLateShutdown
                }
            };
        }
        UnloadOneResult::Unavailable
    }

    async fn prepare_eviction(
        &self,
        manager: &ThreadManagerState,
        claim: &V2EvictionClaim,
        deadline: Instant,
    ) -> EvictionPreparation {
        let candidate_thread_id = claim.resident.thread_id;
        let publication = manager
            .acquire_thread_registry_lease(candidate_thread_id)
            .await;
        if !self.is_current_claim(claim) {
            return EvictionPreparation::Stale;
        }
        let Some(candidate_thread) = manager
            .get_thread(candidate_thread_id)
            .await
            .ok()
            .filter(|thread| claim.resident.matches(thread) && is_resident_candidate(thread))
        else {
            // Neither detach nor a replacement proves retirement.
            return EvictionPreparation::Unavailable;
        };
        if Instant::now() >= deadline {
            return EvictionPreparation::Unavailable;
        }
        // Idleness alone is not ownership: exclude newly accepted input
        // through materialization, irreversible shutdown and exact removal.
        let Some(residency_pin) = candidate_thread.try_pin_for_eviction() else {
            return EvictionPreparation::Unavailable;
        };
        if !is_unloadable(candidate_thread.as_ref()).await {
            return EvictionPreparation::Unavailable;
        }
        let now = Instant::now();
        if now >= deadline {
            return EvictionPreparation::Unavailable;
        }
        let materialize_deadline = deadline.min(now + RESIDENCY_MATERIALIZE_TIMEOUT);
        match timeout_at(
            materialize_deadline,
            candidate_thread.try_ensure_rollout_materialized(),
        )
        .await
        {
            Ok(Ok(())) if Instant::now() < materialize_deadline => {}
            Ok(Err(err)) => {
                warn!("failed to materialize v2 resident thread {candidate_thread_id}: {err}");
                return EvictionPreparation::Unavailable;
            }
            Ok(Ok(())) | Err(_) => {
                warn!("timed out materializing v2 resident thread {candidate_thread_id}");
                return EvictionPreparation::Unavailable;
            }
        }
        drop(publication);
        EvictionPreparation::Ready(candidate_thread, residency_pin)
    }

    fn candidate_count(
        &self,
        protected_thread_id: Option<ThreadId>,
        attempted: &HashSet<ThreadId>,
    ) -> usize {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state
            .residents
            .iter()
            .filter(|resident| state.can_claim(resident.thread_id, protected_thread_id, attempted))
            .count()
    }

    fn claim_lru_candidate(
        self: &Arc<Self>,
        protected_thread_id: Option<ThreadId>,
        attempted: &HashSet<ThreadId>,
        deadline: Instant,
    ) -> Option<V2EvictionClaim> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let candidates_to_scan = state.residents.len();
        for _ in 0..candidates_to_scan {
            if Instant::now() >= deadline {
                return None;
            }
            let resident = state.residents.pop_front()?;
            if !state.can_claim(resident.thread_id, protected_thread_id, attempted) {
                state.residents.push_back(resident);
                continue;
            }
            return Some(self.begin_eviction(&mut state, resident));
        }
        None
    }

    fn claim_idle(self: &Arc<Self>, thread_id: ThreadId, thread: &Arc<CodexThread>) -> IdleClaim {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.evicting.contains_key(&thread_id) {
            return IdleClaim::InUse;
        }
        let Some(index) = state.residents.iter().position(|resident| resident.matches(thread))
        else {
            return IdleClaim::NotResident;
        };
        if state.residents[index].last_used.elapsed() < RECENT_USE_WINDOW {
            return IdleClaim::InUse;
        }
        match state.residents.remove(index) {
            Some(resident) => IdleClaim::Claimed(self.begin_eviction(&mut state, resident)),
            None => IdleClaim::NotResident,
        }
    }

    /// Move a resident that left the queue under this same lock into a claim.
    fn begin_eviction(
        self: &Arc<Self>,
        state: &mut V2ResidencyState,
        resident: ResidentGeneration,
    ) -> V2EvictionClaim {
        let (completion, _) = watch::channel(false);
        let completion = Arc::new(completion);
        state.evicting.insert(
            resident.thread_id,
            EvictingGeneration {
                resident: resident.clone(),
                completion: Arc::clone(&completion),
            },
        );
        V2EvictionClaim {
            residency: Arc::clone(self),
            resident,
            completion,
            active: true,
        }
    }

    fn register_generation(
        self: &Arc<Self>,
        lease: &ThreadRegistryLease,
        thread_id: ThreadId,
        thread: &Arc<CodexThread>,
    ) -> ResidentGeneration {
        let owner: Arc<dyn V2ResidencyOwner> = self.clone();
        ResidentGeneration {
            thread_id,
            thread: Arc::downgrade(thread),
            last_used: Instant::now(),
            _registration: lease.register_v2_residency_owner(Arc::downgrade(&owner)),
        }
    }

    fn touch_or_watch_eviction(&self, resident: ResidentGeneration) -> Option<watch::Receiver<bool>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(evicting) = state.evicting_generation(&resident) {
            return Some(evicting.completion.subscribe());
        }
        touch_resident(&mut state.residents, resident);
        None
    }

    fn remove_matching(&self, thread_id: ThreadId, matches: impl Fn(&ResidentGeneration) -> bool) {
        let completion = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state
                .residents
                .retain(|resident| resident.thread_id != thread_id || !matches(resident));
            if state
                .evicting
                .get(&thread_id)
                .is_some_and(|evicting| matches(&evicting.resident))
            {
                state
                    .evicting
                    .remove(&thread_id)
                    .map(|evicting| evicting.completion)
            } else {
                None
            }
        };
        if let Some(completion) = completion {
            let _ = completion.send(true);
        }
    }

    fn commit_slot(&self, resident: ResidentGeneration) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.pending_slots = state.pending_slots.saturating_sub(1);
        if state.evicting_generation(&resident).is_none() {
            touch_resident(&mut state.residents, resident);
        }
    }

    fn release_pending_slot(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.pending_slots = state.pending_slots.saturating_sub(1);
    }

    fn is_current_claim(&self, claim: &V2EvictionClaim) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_current_claim(claim)
    }

    fn finish_eviction(&self, claim: &V2EvictionClaim, disposition: EvictionDisposition) -> bool {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let thread_id = claim.resident.thread_id;
            if !state.is_current_claim(claim) {
                return false;
            }
            state.evicting.remove(&thread_id);
            match disposition {
                EvictionDisposition::ConvertToPending => {
                    state.pending_slots = state.pending_slots.saturating_add(1);
                }
                EvictionDisposition::RestoreResident => {
                    state.residents.push_back(claim.resident.clone());
                }
                EvictionDisposition::Discard => {}
            }
        }
        let _ = claim.completion.send(true);
        true
    }
}

impl V2ResidencyState {
    // A claimed eviction still owns its charge until retirement is confirmed.
    fn charged_slots(&self) -> usize {
        self.residents
            .len()
            .saturating_add(self.pending_slots)
            .saturating_add(self.evicting.len())
    }

    fn holds(&self, thread: &Arc<CodexThread>) -> bool {
        self.residents.iter().any(|resident| resident.matches(thread))
            || self.evicting.values().any(|evicting| evicting.resident.matches(thread))
    }

    fn evicting_generation(&self, resident: &ResidentGeneration) -> Option<&EvictingGeneration> {
        self.evicting
            .get(&resident.thread_id)
            .filter(|evicting| evicting.resident.thread.ptr_eq(&resident.thread))
    }

    fn is_current_claim(&self, claim: &V2EvictionClaim) -> bool {
        self.evicting
            .get(&claim.resident.thread_id)
            .is_some_and(|evicting| Arc::ptr_eq(&evicting.completion, &claim.completion))
    }

    fn can_claim(
        &self,
        thread_id: ThreadId,
        protected_thread_id: Option<ThreadId>,
        attempted: &HashSet<ThreadId>,
    ) -> bool {
        Some(thread_id) != protected_thread_id
            && !attempted.contains(&thread_id)
            && !self.evicting.contains_key(&thread_id)
    }
}

impl V2ResidencyOwner for V2Residency {
    fn retire_resident_generation(&self, thread_id: ThreadId, expected: &Arc<CodexThread>) {
        self.remove_matching(thread_id, |resident| resident.matches(expected));
    }
}

/// Transfer the claim before shutdown can be accepted. Cancellation of the
/// requester must never restore a runtime whose shutdown is underway.
fn retire_claimed_resident(
    manager: &Arc<ThreadManagerState>,
    thread: Arc<CodexThread>,
    residency_pin: OwnedRwLockWriteGuard<()>,
    claim: V2EvictionClaim,
) -> oneshot::Receiver<CompletedUnloadResult> {
    let (completion_tx, completion_rx) = oneshot::channel();
    let manager = Arc::clone(manager);
    tokio::spawn(async move {
        let _residency_pin = residency_pin;
        let thread_id = claim.resident.thread_id;
        let retirement = match thread.retire_stopped_generation().await {
            Ok(retirement) => retirement,
            Err(err) => {
                warn!("v2 resident thread {thread_id} did not confirm retirement: {err}");
                claim.restore();
                let _ = completion_tx.send(CompletedUnloadResult::Retry);
                return;
            }
        };
        let result =
            finish_completed_unload(&manager, thread_id, &thread, &retirement, claim).await;
        let _ = completion_tx.send(result);
    });
    completion_rx
}

async fn finish_completed_unload(
    manager: &Arc<ThreadManagerState>,
    candidate_thread_id: ThreadId,
    candidate_thread: &Arc<CodexThread>,
    retirement: &StoppedThreadRetirement,
    claim: V2EvictionClaim,
) -> CompletedUnloadResult {
    let mut claim = Some(claim);
    let mut slot = None;
    match manager
        .remove_stopped_thread_if_same(candidate_thread_id, candidate_thread, retirement, || {
            slot = claim.take().and_then(V2EvictionClaim::into_pending_slot);
        })
        .await
    {
        Ok(true) => {
            return slot.map_or(CompletedUnloadResult::Retry, CompletedUnloadResult::Reserved);
        }
        Ok(false) => {}
        Err(error) => {
            warn!(%candidate_thread_id, %error, "retaining unconfirmed v2 resident generation");
            return CompletedUnloadResult::Retry;
        }
    }
    // This claim's generation is confirmed drained even if another owner
    // detached it first. Never reattach it or change a replacement's charge.
    if let Some(claim) = claim {
        claim.discard();
    }
    CompletedUnloadResult::Retry
}

impl V2EvictionClaim {
    fn into_pending_slot(mut self) -> Option<V2ResidencySlot> {
        self.finish(EvictionDisposition::ConvertToPending)
            .then(|| V2ResidencySlot {
                residency: Arc::clone(&self.residency),
                active: true,
            })
    }

    fn restore(mut self) {
        self.finish(EvictionDisposition::RestoreResident);
    }

    fn discard(mut self) {
        self.finish(EvictionDisposition::Discard);
    }

    fn finish(&mut self, disposition: EvictionDisposition) -> bool {
        if !self.active {
            return false;
        }
        self.active = false;
        self.residency.finish_eviction(self, disposition)
    }
}

impl Drop for V2EvictionClaim {
    fn drop(&mut self) {
        self.finish(EvictionDisposition::RestoreResident);
    }
}

fn residency_acquisition_timeout() -> CodexErr {
    CodexErr::UnsupportedOperation(
        "agent residency acquisition timed out; any shutdown in progress still owns its capacity".into(),
    )
}

fn touch_resident(residents: &mut VecDeque<ResidentGeneration>, resident: ResidentGeneration) {
    residents.retain(|current| {
        current.thread_id != resident.thread_id || !current.thread.ptr_eq(&resident.thread)
    });
    residents.push_back(resident);
}

fn is_resident_candidate(thread: &CodexThread) -> bool {
    super::is_thread_spawn(&thread.session_source)
}

async fn is_unloadable(thread: &CodexThread) -> bool {
    let session = &thread.codex.session;
    if !matches!(
        thread.agent_status().await,
        AgentStatus::Completed(_)
            | AgentStatus::CompletedWithSurface { .. }
            | AgentStatus::Stopped { .. }
            | AgentStatus::Errored(_)
            | AgentStatus::Interrupted
    ) || session.active_turn.lock().await.is_some()
    {
        return false;
    }
    // Drop the active-turn observation before the queue's atomic recheck takes
    // that lock. Recovered user input is work too, not just mailbox traffic.
    // Non-trigger mail stays with the registry-retained InputQueue across eviction.
    !session
        .input_queue
        .has_pending_input(&session.active_turn)
        .await
}

