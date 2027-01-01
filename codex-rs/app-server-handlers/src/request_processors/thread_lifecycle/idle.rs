use super::EvictionCompletion;
use super::ListenerTaskContext;
use super::THREAD_UNLOADING_DELAY;
use super::ensure_listener_task_running;
use super::finish_thread_unload;
use super::retry_owned_thread_retirement;
use super::thread_closing_error;
use crate::request_processors::Arc;
use crate::request_processors::CodexThread;
use crate::request_processors::ConnectionId;
use crate::request_processors::HashMap;
use crate::request_processors::HashSet;
use crate::request_processors::Instant;
use crate::request_processors::JSONRPCErrorError;
use crate::request_processors::Mutex;
use crate::request_processors::Result;
use crate::request_processors::Semaphore;
use crate::request_processors::SubscriptionKind;
use crate::request_processors::ThreadId;
use crate::request_processors::ThreadState;
use crate::request_processors::ThreadStateManager;
use crate::request_processors::ThreadStatus;
use crate::request_processors::oneshot;
use crate::request_processors::thread_list_state::WeakGateRegistry;
use crate::request_processors::watch;
use crate::thread_state::ResumeSubscriptionFence;
use crate::thread_status::ThreadStatusSubscription;
use tokio::sync::mpsc;

const MAX_INACTIVE_THREADS: usize = 8;

struct EligibleThread {
    sequence: u64,
    listener_generation: u64,
    evict_tx: mpsc::Sender<EvictionRequest>,
}

pub(super) enum ThreadConnectionAdmission<T> {
    Admitted(T),
    ConnectionClosed,
    ThreadClosing,
}

#[derive(Default)]
struct EvictionRequest {
    completion: Option<oneshot::Sender<()>>,
}

#[derive(Default)]
struct ThreadUnloadAuthorityState {
    unloading: HashSet<ThreadId>,
    eligible: HashMap<ThreadId, EligibleThread>,
    eligibility_owners: HashMap<ThreadId, u64>,
    next_sequence: u64,
}

impl ThreadUnloadAuthorityState {
    fn remove_closed_eligible(&mut self) {
        let closed = self
            .eligible
            .iter()
            .filter(|(_, entry)| entry.evict_tx.is_closed())
            .map(|(thread_id, _)| *thread_id)
            .collect::<Vec<_>>();
        for closed_thread_id in closed {
            self.eligible.remove(&closed_thread_id);
            self.eligibility_owners.remove(&closed_thread_id);
        }
    }

    fn oldest_eligible(&self) -> Option<(&ThreadId, &EligibleThread)> {
        self.eligible.iter().min_by_key(|(_, entry)| entry.sequence)
    }

    fn take_oldest_eligible(&mut self) -> Option<(ThreadId, EligibleThread)> {
        let (&thread_id, _) = self.oldest_eligible()?;
        self.eligible
            .remove(&thread_id)
            .map(|entry| (thread_id, entry))
    }
}

pub(crate) struct PendingThreadUnloads {
    state: Mutex<ThreadUnloadAuthorityState>,
    admission_gates: std::sync::Mutex<WeakGateRegistry<ThreadId, Semaphore>>,
    /// Told after every unload marker that is released.
    finished: tokio::sync::Notify,
}

impl Default for PendingThreadUnloads {
    fn default() -> Self {
        Self {
            state: Mutex::new(ThreadUnloadAuthorityState::default()),
            admission_gates: Default::default(),
            finished: Default::default(),
        }
    }
}

impl PendingThreadUnloads {
    fn admission_gate(&self, thread_id: ThreadId) -> Arc<Semaphore> {
        self.admission_gates
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert_with(thread_id, || Semaphore::new(1))
    }

    pub(in crate::request_processors) async fn begin(&self, thread_id: ThreadId) -> bool {
        let gate = self.admission_gate(thread_id);
        let Ok(_admission_permit) = gate.acquire().await else {
            return false;
        };
        let mut state = self.state.lock().await;
        state.eligible.remove(&thread_id);
        state.eligibility_owners.remove(&thread_id);
        state.unloading.insert(thread_id)
    }

    pub(in crate::request_processors) async fn finish(&self, thread_id: &ThreadId) {
        self.state.lock().await.unloading.remove(thread_id);
        self.finished.notify_waiters();
    }

    /// Waits until no unload of this thread is pending. The caller holds no thread permit.
    pub(in crate::request_processors) async fn wait_until_finished(&self, thread_id: &ThreadId) {
        loop {
            let mut finished = std::pin::pin!(self.finished.notified());
            // Listen before looking, so that a marker released in between still wakes this.
            finished.as_mut().enable();
            if !self.contains(thread_id).await {
                return;
            }
            finished.await;
        }
    }

    pub(in crate::request_processors) async fn contains(&self, thread_id: &ThreadId) -> bool {
        self.state.lock().await.unloading.contains(thread_id)
    }

    pub(super) async fn admit_listener_connection(
        &self,
        thread_state_manager: &ThreadStateManager,
        thread_id: ThreadId,
        connection_id: ConnectionId,
        raw_events_enabled: bool,
        kind: SubscriptionKind,
    ) -> ThreadConnectionAdmission<Arc<Mutex<ThreadState>>> {
        let gate = self.admission_gate(thread_id);
        let Ok(_admission_permit) = gate.acquire().await else {
            return ThreadConnectionAdmission::ThreadClosing;
        };
        if self.state.lock().await.unloading.contains(&thread_id) {
            return ThreadConnectionAdmission::ThreadClosing;
        }
        let thread_state = thread_state_manager
            .try_ensure_connection_subscribed(thread_id, connection_id, raw_events_enabled, kind)
            .await;
        match thread_state {
            Some(thread_state) => ThreadConnectionAdmission::Admitted(thread_state),
            None => ThreadConnectionAdmission::ConnectionClosed,
        }
    }

    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Retain the listener generation guard through connection admission and response enqueue"
    )]
    pub(super) async fn prepare_resume_connection<'a>(
        &self,
        thread_state_manager: &'a ThreadStateManager,
        thread_id: ThreadId,
        connection_id: ConnectionId,
        thread_state: &'a Mutex<ThreadState>,
        listener_generation: u64,
    ) -> Result<
        ThreadConnectionAdmission<
            impl FnOnce() -> (
                tokio::sync::OwnedSemaphorePermit,
                tokio::sync::MutexGuard<'a, ThreadState>,
                ResumeSubscriptionFence,
            ) + 'a,
        >,
        JSONRPCErrorError,
    > {
        let gate = self.admission_gate(thread_id);
        let Ok(admission_permit) = gate.acquire_owned().await else {
            return Ok(ThreadConnectionAdmission::ThreadClosing);
        };
        if self.state.lock().await.unloading.contains(&thread_id) {
            return Ok(ThreadConnectionAdmission::ThreadClosing);
        }
        // Match listener admission's gate -> thread-state lock order. Retain both
        // until publication so neither unload nor a listener swap can intervene.
        let state = thread_state.lock().await;
        if state.listener_generation != listener_generation || state.listener_command_tx().is_none()
        {
            return Err(thread_closing_error(thread_id));
        }
        if let Some(publish) = thread_state_manager
            .prepare_connection_subscription(thread_id, connection_id, thread_state)
            .await
            .map_err(|()| thread_closing_error(thread_id))?
        {
            // Returning this closure does not subscribe. A deadline or disconnect
            // can still discard it without modifying either side of the index.
            Ok(ThreadConnectionAdmission::Admitted(move || {
                (admission_permit, state, publish())
            }))
        } else {
            Ok(ThreadConnectionAdmission::ConnectionClosed)
        }
    }

    async fn set_eligible(
        &self,
        thread_id: ThreadId,
        listener_generation: u64,
        eligible: bool,
        evict_tx: &mpsc::Sender<EvictionRequest>,
    ) {
        let evict_tx = {
            let mut state = self.state.lock().await;
            state.remove_closed_eligible();
            if state.unloading.contains(&thread_id) {
                state.eligible.remove(&thread_id);
                state.eligibility_owners.remove(&thread_id);
                return;
            }
            match state.eligibility_owners.get(&thread_id).copied() {
                Some(owner_generation) if owner_generation == listener_generation => {}
                Some(owner_generation)
                    if listener_generation_is_newer(listener_generation, owner_generation) =>
                {
                    state
                        .eligibility_owners
                        .insert(thread_id, listener_generation);
                }
                Some(_) => return,
                None => {
                    state
                        .eligibility_owners
                        .insert(thread_id, listener_generation);
                }
            }
            if !eligible {
                state.eligible.remove(&thread_id);
                return;
            }
            if let Some(entry) = state.eligible.get_mut(&thread_id) {
                entry.listener_generation = listener_generation;
                entry.evict_tx = evict_tx.clone();
            } else {
                let sequence = state.next_sequence;
                state.next_sequence = state.next_sequence.wrapping_add(1);
                state.eligible.insert(
                    thread_id,
                    EligibleThread {
                        sequence,
                        listener_generation,
                        evict_tx: evict_tx.clone(),
                    },
                );
            }
            // Failed/uncertain retirements still occupy memory and residency;
            // their surviving owners remain counted until actual cleanup.
            if state.eligible.len().saturating_add(state.unloading.len()) <= MAX_INACTIVE_THREADS {
                return;
            }
            state.take_oldest_eligible()
        };
        if let Some((thread_id, entry)) = evict_tx
            && matches!(entry.evict_tx.try_send(EvictionRequest::default()),
            Err(mpsc::error::TrySendError::Closed(_)))
        {
            self.unregister_eligibility(thread_id, entry.listener_generation)
                .await;
        }
    }

    async fn unregister_eligibility(&self, thread_id: ThreadId, listener_generation: u64) {
        let mut state = self.state.lock().await;
        if state.eligibility_owners.get(&thread_id) == Some(&listener_generation) {
            state.eligibility_owners.remove(&thread_id);
            state.eligible.remove(&thread_id);
        }
    }

    pub(crate) async fn evict_one_eligible_and_wait(&self) {
        let candidate = {
            let mut state = self.state.lock().await;
            state.remove_closed_eligible();
            state.oldest_eligible().map(|(&thread_id, entry)| {
                (
                    thread_id,
                    entry.listener_generation,
                    entry.sequence,
                    entry.evict_tx.clone(),
                )
            })
        };
        let Some((thread_id, listener_generation, sequence, evict_tx)) = candidate else {
            return;
        };
        // While waiting for queue capacity, cancellation must not lose the eligible
        // entry. Once queued, the listener owns the eviction independently of us.
        let Ok(permit) = evict_tx.reserve_owned().await else {
            self.unregister_eligibility(thread_id, listener_generation)
                .await;
            return;
        };
        let completion_rx = {
            let mut state = self.state.lock().await;
            if !state.eligible.get(&thread_id).is_some_and(|entry| {
                entry.listener_generation == listener_generation && entry.sequence == sequence
            }) {
                return;
            }
            let (completion_tx, completion_rx) = oneshot::channel();
            state.eligible.remove(&thread_id);
            permit.send(EvictionRequest {
                completion: Some(completion_tx),
            });
            completion_rx
        };
        let _ = completion_rx.await;
    }

}

fn listener_generation_is_newer(candidate: u64, current: u64) -> bool {
    let distance = candidate.wrapping_sub(current);
    distance != 0 && distance < (1_u64 << 63)
}

pub(super) struct UnloadingState {
    thread_id: ThreadId,
    conversation: Arc<CodexThread>,
    authority: Arc<PendingThreadUnloads>,
    kept_loaded_rx: watch::Receiver<bool>,
    kept_loaded: (bool, Instant),
    thread_status_rx: ThreadStatusSubscription,
    is_active: (bool, Instant),
    evict_tx: mpsc::Sender<EvictionRequest>,
    evict_rx: mpsc::Receiver<EvictionRequest>,
    listener_generation: Option<u64>,
}

pub(super) enum UnloadingTrigger {
    IdleTimeout,
    LruPressure(EvictionCompletion),
}

impl UnloadingState {
    pub(super) async fn new(
        listener_task_context: &ListenerTaskContext,
        thread_id: ThreadId,
        conversation: Arc<CodexThread>,
    ) -> Option<Self> {
        let kept_loaded_rx = listener_task_context
            .thread_state_manager
            .subscribe_to_kept_loaded(thread_id)
            .await?;
        let thread_status_rx = listener_task_context.thread_watch_manager.subscribe(thread_id);
        let kept_loaded = (*kept_loaded_rx.borrow(), Instant::now());
        let is_active = (
            matches!(*thread_status_rx.borrow(), ThreadStatus::Active { .. }),
            Instant::now(),
        );
        // A pending request already attempts eviction of this listener.
        let (evict_tx, evict_rx) = mpsc::channel(1);
        let state = Self {
            thread_id,
            conversation,
            authority: listener_task_context.pending_thread_unloads.clone(),
            kept_loaded_rx,
            kept_loaded,
            thread_status_rx,
            is_active,
            evict_tx,
            evict_rx,
            listener_generation: None,
        };
        Some(state)
    }

    pub(super) async fn register_listener(&mut self, listener_generation: u64) {
        self.listener_generation = Some(listener_generation);
        self.sync_eligibility().await;
    }

    fn unloading_target(&self) -> Option<Instant> {
        match (self.kept_loaded, self.is_active) {
            ((false, released_since), (false, is_inactive_since)) => {
                Some(std::cmp::max(released_since, is_inactive_since) + THREAD_UNLOADING_DELAY)
            }
            _ => None,
        }
    }

    fn sync_receiver_values(&mut self) {
        let kept_loaded = *self.kept_loaded_rx.borrow();
        if self.kept_loaded.0 != kept_loaded {
            self.kept_loaded = (kept_loaded, Instant::now());
        }

        let is_active = matches!(*self.thread_status_rx.borrow(), ThreadStatus::Active { .. });
        if self.is_active.0 != is_active {
            self.is_active = (is_active, Instant::now());
        }
    }

    pub(super) fn should_unload_now(&mut self) -> bool {
        self.sync_receiver_values();
        self.unloading_target()
            .is_some_and(|target| target <= Instant::now())
    }

    pub(super) fn is_unload_eligible(&mut self) -> bool {
        self.sync_receiver_values();
        !self.kept_loaded.0 && !self.is_active.0
    }

    async fn sync_eligibility(&self) {
        let Some(listener_generation) = self.listener_generation else {
            return;
        };
        self.authority
            .set_eligible(
                self.thread_id,
                listener_generation,
                // The residency owner of an agent can refuse an unload, and pressure would ask
                // it again at once. Agents leave through the idle timer instead.
                !self.kept_loaded.0
                    && !self.is_active.0
                    && !self.conversation.is_resident_agent(),
                &self.evict_tx,
            )
            .await;
    }

    pub(super) async fn unregister(&self) {
        if let Some(listener_generation) = self.listener_generation {
            self.authority
                .unregister_eligibility(self.thread_id, listener_generation)
                .await;
        }
    }

    pub(super) fn note_thread_activity_observed(&mut self) {
        if !self.is_active.0 {
            self.is_active = (false, Instant::now());
        }
    }

    pub(super) async fn wait_for_unloading_trigger(&mut self) -> Option<UnloadingTrigger> {
        loop {
            self.sync_receiver_values();
            self.sync_eligibility().await;
            let unloading_target = self.unloading_target();
            if let Some(target) = unloading_target
                && target <= Instant::now()
            {
                return Some(UnloadingTrigger::IdleTimeout);
            }
            let unloading_sleep = async {
                if let Some(target) = unloading_target {
                    tokio::time::sleep_until(target.into()).await;
                } else {
                    futures::future::pending::<()>().await;
                }
            };
            tokio::select! {
                _ = unloading_sleep => return Some(UnloadingTrigger::IdleTimeout),
                evict = self.evict_rx.recv() => {
                    let request = evict?;
                    return Some(UnloadingTrigger::LruPressure(EvictionCompletion(
                        request.completion,
                    )));
                },
                changed = self.kept_loaded_rx.changed() => {
                    if changed.is_err() {
                        return None;
                    }
                    self.sync_receiver_values();
                },
                changed = self.thread_status_rx.changed() => {
                    if changed.is_err() {
                        return None;
                    }
                    self.sync_receiver_values();
                },
            }
        }
    }
}

/// Starts the listener that owns idle unload for a created thread with no
/// connection to subscribe. Subscription normally starts it, so a creator that
/// disconnects before attaching would otherwise leave the loaded thread
/// unsupervised until the server exits.
pub(in crate::request_processors) async fn supervise_unsubscribed_thread(
    listener_task_context: ListenerTaskContext,
    conversation_id: ThreadId,
    conversation: Arc<CodexThread>,
) -> Result<(), JSONRPCErrorError> {
    if listener_task_context
        .pending_thread_unloads
        .contains(&conversation_id)
        .await
    {
        return Ok(());
    }
    let thread_state = listener_task_context
        .thread_state_manager
        .thread_state(conversation_id)
        .await;
    let result = ensure_listener_task_running(
        listener_task_context.clone(),
        conversation_id,
        Arc::clone(&conversation),
        Arc::clone(&thread_state),
    )
    .await;
    if result.is_err() {
        let pending = &listener_task_context.pending_thread_unloads;
        let gate = pending.admission_gate(conversation_id);
        // Match the normal attachment gate. If another connection gained
        // custody, it owns attachment; don't retire its runtime here.
        let retire = {
            let Ok(_admission) = gate.acquire().await else {
                return result;
            };
            let has_listener = thread_state.lock().await.listener_matches(&conversation);
            if has_listener
                || !listener_task_context
                    .thread_state_manager
                    .subscribed_connection_ids(conversation_id)
                    .await
                    .is_empty()
                || !listener_task_context
                    .thread_manager
                    .get_thread(conversation_id)
                    .await
                    .is_ok_and(|current| Arc::ptr_eq(&current, &conversation))
            {
                return result;
            }
            let mut state = pending.state.lock().await;
            state.eligible.remove(&conversation_id);
            state.eligibility_owners.remove(&conversation_id);
            state.unloading.insert(conversation_id)
        };
        if retire {
            // Listener registration can fail after the creator has left (for
            // example, native watcher creation). Publish the reap owner before
            // any await so the stopped generation cannot be stranded again.
            tokio::spawn(async move {
                retry_owned_thread_retirement(conversation_id, || {
                    finish_thread_unload(
                        &listener_task_context.thread_manager,
                        &listener_task_context.outgoing,
                        &listener_task_context.pending_thread_unloads,
                        &listener_task_context.thread_state_manager,
                        &listener_task_context.thread_watch_manager,
                        listener_task_context.thread_queue_processor.as_ref(),
                        conversation_id,
                        &conversation,
                        /*emit_thread_closed*/ true,
                        /*allow_confirmed_loop_failure*/ true,
                    )
                })
                .await;
            });
        }
    }
    result
}
