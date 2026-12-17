use super::thread_list_state::WeakGateRegistry;
use super::token_usage_replay::TokenUsageReplaySnapshot;
use super::AgentStatus;
use super::Arc;
use super::CancellationToken;
use super::CodexThread;
use super::ConnectionId;
use super::Duration;
use super::EventMsg;
use super::HashMap;
use super::HashSet;
use super::Instant;
use super::JSONRPCErrorError;
use super::Mutex;
use super::OutgoingMessageSender;
use super::RequestId;
use super::Result;
use super::RolloutItem;
use super::Semaphore;
use super::ServerNotification;
use super::ServerRequestResolvedNotification;
use super::SkillsWatcher;
use super::SortDirection;
use super::Thread;
use super::ThreadClosedNotification;
use super::ThreadConfigSnapshot;
use super::ThreadId;
use super::ThreadListState;
use super::ThreadListenerCommand;
use super::ThreadManager;
use super::ThreadQueueRequestProcessor;
use super::ThreadResumeResponse;
use super::ThreadScopedOutgoingMessageSender;
use super::ThreadState;
use super::ThreadStateManager;
use super::ThreadStatus;
use super::ThreadWatchManager;
use super::Turn;
use super::TurnItemsView;
use super::apply_bespoke_event_handling;
use crate::bespoke_event_handling::CommandOutputDecoder;
use super::build_legacy_api_turns_from_rollout_items;
use super::info;
use super::internal_error;
use super::invalid_request;
use super::oneshot;
use super::resolve_thread_status;
use super::send_thread_token_usage_update_to_connection;
use super::thread_response_active_permission_profile;
use super::thread_settings_from_config_snapshot;
use super::warn;
use super::watch;
use crate::thread_state::ResumeSubscriptionFence;
use crate::thread_status::ThreadStatusSubscription;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use codex_protocol::error::CodexErr;
use futures::FutureExt;
use futures::future::Either;
use tokio::sync::mpsc;

pub(super) const THREAD_UNLOADING_DELAY: Duration = Duration::from_secs(5 * 60);
pub(super) const THREAD_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_INACTIVE_THREADS: usize = 8;

pub(super) fn thread_closing_error(thread_id: ThreadId) -> JSONRPCErrorError {
    JSONRPCErrorError {
        // Desktop retries transient unloads using this message; keep every
        // admission stage on the same wire contract.
        data: Some(serde_json::json!({"reason": "threadClosing"})),
        ..invalid_request(format!(
            "thread {thread_id} is closing; retry thread/resume after the thread is closed"
        ))
    }
}

async fn release_turn_start_for_event(
    thread_state_manager: &ThreadStateManager,
    thread_id: ThreadId,
    event_turn_id: &str,
    event: &EventMsg,
    active_turn_id: Option<&str>,
) {
    let is_terminal = matches!(event, EventMsg::TurnAborted(_) | EventMsg::TurnComplete(_));
    let failed_before_start =
        matches!(event, EventMsg::Error(_)) && active_turn_id != Some(event_turn_id);
    if is_terminal || failed_before_start {
        thread_state_manager
            .release_turn_start(thread_id, event_turn_id)
            .await;
    }
}

struct EligibleThread {
    sequence: u64,
    listener_generation: u64,
    evict_tx: mpsc::Sender<EvictionRequest>,
}

enum ThreadConnectionAdmission<T> {
    Admitted(T),
    ConnectionClosed,
    ThreadClosing,
}

#[derive(Default)]
struct EvictionRequest {
    completion: Option<oneshot::Sender<()>>,
}

pub(super) struct EvictionCompletion(Option<oneshot::Sender<()>>);

impl Drop for EvictionCompletion {
    fn drop(&mut self) {
        if let Some(completion) = self.0.take() {
            let _ = completion.send(());
        }
    }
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
}

impl Default for PendingThreadUnloads {
    fn default() -> Self {
        Self {
            state: Mutex::new(ThreadUnloadAuthorityState::default()),
            admission_gates: Default::default(),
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

    pub(super) async fn begin(&self, thread_id: ThreadId) -> bool {
        let gate = self.admission_gate(thread_id);
        let Ok(_admission_permit) = gate.acquire().await else {
            return false;
        };
        let mut state = self.state.lock().await;
        state.eligible.remove(&thread_id);
        state.eligibility_owners.remove(&thread_id);
        state.unloading.insert(thread_id)
    }

    pub(super) async fn finish(&self, thread_id: &ThreadId) {
        self.state.lock().await.unloading.remove(thread_id);
    }

    pub(super) async fn contains(&self, thread_id: &ThreadId) -> bool {
        self.state.lock().await.unloading.contains(thread_id)
    }

    async fn admit_listener_connection(
        &self,
        thread_state_manager: &ThreadStateManager,
        thread_id: ThreadId,
        connection_id: ConnectionId,
        raw_events_enabled: bool,
    ) -> ThreadConnectionAdmission<Arc<Mutex<ThreadState>>> {
        let gate = self.admission_gate(thread_id);
        let Ok(_admission_permit) = gate.acquire().await else {
            return ThreadConnectionAdmission::ThreadClosing;
        };
        if self.state.lock().await.unloading.contains(&thread_id) {
            return ThreadConnectionAdmission::ThreadClosing;
        }
        let thread_state = thread_state_manager
            .try_ensure_connection_subscribed(thread_id, connection_id, raw_events_enabled)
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
    async fn prepare_resume_connection<'a>(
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
            return Err(resume_listener_changed_error(thread_id));
        }
        if let Some(publish) = thread_state_manager
            .prepare_connection_subscription(thread_id, connection_id, thread_state)
            .await
            .map_err(|()| resume_listener_changed_error(thread_id))?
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

#[derive(Clone)]
pub(super) struct ListenerTaskContext {
    pub(super) thread_queue_processor: Option<ThreadQueueRequestProcessor>,
    pub(super) thread_manager: Arc<ThreadManager>,
    pub(super) thread_state_manager: ThreadStateManager,
    pub(super) outgoing: Arc<OutgoingMessageSender>,
    pub(super) pending_thread_unloads: Arc<PendingThreadUnloads>,
    pub(super) thread_watch_manager: ThreadWatchManager,
    pub(super) thread_list_state_permit: Arc<ThreadListState>,
    pub(super) skills_watcher: Arc<SkillsWatcher>,
}

struct UnloadingState {
    thread_id: ThreadId,
    authority: Arc<PendingThreadUnloads>,
    delay: Duration,
    has_subscribers_rx: watch::Receiver<bool>,
    has_subscribers: (bool, Instant),
    thread_status_rx: ThreadStatusSubscription,
    is_active: (bool, Instant),
    evict_tx: mpsc::Sender<EvictionRequest>,
    evict_rx: mpsc::Receiver<EvictionRequest>,
    listener_generation: Option<u64>,
}

enum UnloadingTrigger {
    IdleTimeout,
    LruPressure(EvictionCompletion),
}

impl UnloadingState {
    async fn new(
        listener_task_context: &ListenerTaskContext,
        thread_id: ThreadId,
        delay: Duration,
    ) -> Option<Self> {
        let has_subscribers_rx = listener_task_context
            .thread_state_manager
            .subscribe_to_has_connections(thread_id)
            .await?;
        let thread_status_rx = listener_task_context
            .thread_watch_manager
            .subscribe(thread_id)
            .await?;
        let has_subscribers = (*has_subscribers_rx.borrow(), Instant::now());
        let is_active = (
            matches!(*thread_status_rx.borrow(), ThreadStatus::Active { .. }),
            Instant::now(),
        );
        // A pending request already attempts eviction of this listener.
        let (evict_tx, evict_rx) = mpsc::channel(1);
        let state = Self {
            thread_id,
            authority: listener_task_context.pending_thread_unloads.clone(),
            delay,
            has_subscribers_rx,
            has_subscribers,
            thread_status_rx,
            is_active,
            evict_tx,
            evict_rx,
            listener_generation: None,
        };
        Some(state)
    }

    async fn register_listener(&mut self, listener_generation: u64) {
        self.listener_generation = Some(listener_generation);
        self.sync_eligibility().await;
    }

    fn unloading_target(&self) -> Option<Instant> {
        match (self.has_subscribers, self.is_active) {
            ((false, has_no_subscribers_since), (false, is_inactive_since)) => {
                Some(std::cmp::max(has_no_subscribers_since, is_inactive_since) + self.delay)
            }
            _ => None,
        }
    }

    fn sync_receiver_values(&mut self) {
        let has_subscribers = *self.has_subscribers_rx.borrow();
        if self.has_subscribers.0 != has_subscribers {
            self.has_subscribers = (has_subscribers, Instant::now());
        }

        let is_active = matches!(*self.thread_status_rx.borrow(), ThreadStatus::Active { .. });
        if self.is_active.0 != is_active {
            self.is_active = (is_active, Instant::now());
        }
    }

    fn should_unload_now(&mut self) -> bool {
        self.sync_receiver_values();
        self.unloading_target()
            .is_some_and(|target| target <= Instant::now())
    }

    fn is_unload_eligible(&mut self) -> bool {
        self.sync_receiver_values();
        !self.has_subscribers.0 && !self.is_active.0
    }

    async fn sync_eligibility(&self) {
        let Some(listener_generation) = self.listener_generation else {
            return;
        };
        self.authority
            .set_eligible(
                self.thread_id,
                listener_generation,
                !self.has_subscribers.0 && !self.is_active.0,
                &self.evict_tx,
            )
            .await;
    }

    async fn unregister(&self) {
        if let Some(listener_generation) = self.listener_generation {
            self.authority
                .unregister_eligibility(self.thread_id, listener_generation)
                .await;
        }
    }

    fn note_thread_activity_observed(&mut self) {
        if !self.is_active.0 {
            self.is_active = (false, Instant::now());
        }
    }

    async fn wait_for_unloading_trigger(&mut self) -> Option<UnloadingTrigger> {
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
                changed = self.has_subscribers_rx.changed() => {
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

#[derive(Debug, Eq, PartialEq)]
pub(super) enum IdleThreadShutdownResult {
    ReadyForColdResume,
    Closing,
}

pub(super) enum EnsureConversationListenerResult {
    Attached,
    ConnectionClosed,
}

pub(super) async fn ensure_conversation_listener(
    listener_task_context: ListenerTaskContext,
    conversation_id: ThreadId,
    connection_id: ConnectionId,
    raw_events_enabled: bool,
) -> Result<EnsureConversationListenerResult, JSONRPCErrorError> {
    let conversation = match listener_task_context
        .thread_manager
        .get_thread(conversation_id)
        .await
    {
        Ok(conv) => conv,
        Err(_) => {
            return Err(invalid_request(format!(
                "thread not found: {conversation_id}"
            )));
        }
    };
    ensure_conversation_listener_for_instance(
        listener_task_context,
        conversation_id,
        conversation,
        connection_id,
        raw_events_enabled,
    )
    .await
}

pub(super) async fn ensure_conversation_listener_for_instance(
    listener_task_context: ListenerTaskContext,
    conversation_id: ThreadId,
    conversation: Arc<CodexThread>,
    connection_id: ConnectionId,
    raw_events_enabled: bool,
) -> Result<EnsureConversationListenerResult, JSONRPCErrorError> {
    let thread_state = match listener_task_context
        .pending_thread_unloads
        .admit_listener_connection(
            &listener_task_context.thread_state_manager,
            conversation_id,
            connection_id,
            raw_events_enabled,
        )
        .await
    {
        ThreadConnectionAdmission::Admitted(thread_state) => thread_state,
        ThreadConnectionAdmission::ConnectionClosed => {
            return Ok(EnsureConversationListenerResult::ConnectionClosed);
        }
        ThreadConnectionAdmission::ThreadClosing => {
            return Err(thread_closing_error(conversation_id));
        }
    };
    // The private history index needs input provenance even for clients that
    // did not request experimental raw notifications. Tool outputs stay off.
    conversation.request_raw_user_turn_boundaries();
    if raw_events_enabled {
        // Tell the producer a consumer exists before the listener starts, so no raw event is
        // suppressed for a subscriber that asked for them.
        conversation.request_raw_response_items();
    }
    if let Err(error) = ensure_listener_task_running(
        listener_task_context.clone(),
        conversation_id,
        conversation,
        thread_state,
    )
    .await
    {
        let _ = listener_task_context
            .thread_state_manager
            .unsubscribe_connection_from_thread(conversation_id, connection_id)
            .await;
        return Err(error);
    }
    Ok(EnsureConversationListenerResult::Attached)
}

/// Starts the listener that owns idle unload for a created thread with no
/// connection to subscribe. Subscription normally starts it, so a creator that
/// disconnects before attaching would otherwise leave the loaded thread
/// unsupervised until the server exits.
pub(super) async fn supervise_unsubscribed_thread(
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

pub(super) fn log_listener_attach_result(
    result: Result<EnsureConversationListenerResult, JSONRPCErrorError>,
    thread_id: ThreadId,
    connection_id: ConnectionId,
    thread_kind: &'static str,
) {
    match result {
        Ok(EnsureConversationListenerResult::Attached) => {}
        Ok(EnsureConversationListenerResult::ConnectionClosed) => {
            tracing::debug!(
                thread_id = %thread_id,
                connection_id = ?connection_id,
                "skipping auto-attach for closed connection"
            );
        }
        Err(err) => {
            tracing::warn!(
                "failed to attach listener for {thread_kind} {thread_id}: {message}",
                message = err.message
            );
        }
    }
}

pub(super) async fn ensure_listener_task_running(
    listener_task_context: ListenerTaskContext,
    conversation_id: ThreadId,
    conversation: Arc<CodexThread>,
    thread_state: Arc<Mutex<ThreadState>>,
) -> Result<(), JSONRPCErrorError> {
    let listener_cancellation = CancellationToken::new();
    let Some(mut unloading_state) = UnloadingState::new(
        &listener_task_context,
        conversation_id,
        THREAD_UNLOADING_DELAY,
    )
    .await
    else {
        return Err(thread_closing_error(conversation_id));
    };
    {
        let thread_state = thread_state.lock().await;
        if thread_state.listener_matches(&conversation) {
            return Ok(());
        }
    }
    let config = conversation.config().await;
    let watch_registration = listener_task_context
        .skills_watcher
        .register_thread_config(
            config.as_ref(),
            listener_task_context.thread_manager.as_ref(),
        )
        .await
        .map_err(|err| internal_error(format!("failed to register skills watcher: {err}")))?;
    let thread_settings_baseline =
        thread_settings_from_config_snapshot(&conversation.config_snapshot().await);
    let (mut listener_command_rx, listener_generation) = {
        let mut thread_state = thread_state.lock().await;
        if thread_state.listener_matches(&conversation) {
            return Ok(());
        }
        thread_state.set_listener(
            listener_cancellation.clone(),
            &conversation,
            watch_registration,
            thread_settings_baseline,
        )
    };
    let event_context = listener_task_context.clone();
    let ListenerTaskContext {
        outgoing,
        thread_manager,
        thread_state_manager,
        pending_thread_unloads,
        thread_watch_manager,
        thread_queue_processor,
        ..
    } = listener_task_context;
    let outgoing_for_task = Arc::clone(&outgoing);
    // Publication and spawn must have no intervening await: attachment cancellation
    // must not leave a registered command sender without its owning listener task.
    tokio::spawn(async move {
        unloading_state.register_listener(listener_generation).await;
        let mut shutdown_observed = false;
        let mut command_output = CommandOutputDecoder::default();
        let mut prefer_event = false;
        loop {
            tokio::select! {
                biased;
                _ = listener_cancellation.cancelled() => {
                    // Listener was superseded or the thread is being torn down.
                    break;
                }
                // Give each intake the first poll after the other wins. Resume
                // response/replay and live events still share one serial owner.
                work = next_listener_work(&mut listener_command_rx, &conversation, prefer_event) => match work {
                    ListenerWork::Command(None) => break,
                    ListenerWork::Command(Some(listener_command)) => {
                        prefer_event = true;
                        handle_thread_listener_command(
                            conversation_id,
                            &conversation,
                            &thread_state_manager,
                            &thread_state,
                            &thread_watch_manager,
                            &outgoing_for_task,
                            &pending_thread_unloads,
                            listener_command,
                        )
                        .await;
                    }
                    ListenerWork::Event(event) => {
                        prefer_event = false;
                        let event = match *event {
                            Ok(event) => event,
                            Err(err) => {
                                listener_command_rx.close();
                                if !shutdown_observed {
                                    tracing::warn!("thread.next_event() failed with: {err}");
                                    // Distinguish a stalled live consumer from agent death:
                                    // the unload below leaves resume to the durable history.
                                    if let Some(reason) = conversation.delivery_incomplete_reason() {
                                        tracing::warn!(
                                            event.name = "codex.event_channel.delivery_incomplete",
                                            thread_id = %conversation_id,
                                            reason,
                                            "thread event stream closed after incomplete live delivery; completed work remains in durable history"
                                        );
                                    }
                                    for connection_id in thread_state_manager.subscribed_connection_ids(conversation_id).await {
                                        outgoing_for_task.fail_connection_delivery(connection_id).await;
                                    }
                                }
                                // EOF follows actual terminal-producer drain on a
                                // normal shutdown. On failure, core intake is fenced;
                                // retain an exact-instance shutdown/reap owner before
                                // removing anything from the runtime registry.
                                if pending_thread_unloads.begin(conversation_id).await {
                                    unload_thread_without_subscribers(
                                        thread_manager.clone(),
                                        outgoing_for_task.clone(),
                                        pending_thread_unloads.clone(),
                                        thread_state_manager.clone(),
                                        thread_watch_manager.clone(),
                                        thread_queue_processor.clone(),
                                        conversation_id,
                                        conversation.clone(),
                                        EvictionCompletion(None),
                                    ).await;
                                }
                                break;
                            }
                        };
                        shutdown_observed |= matches!(&event.msg, EventMsg::ShutdownComplete);

                        process_thread_listener_event(
                            &event_context,
                            conversation_id,
                            &conversation,
                            &thread_state,
                            event,
                            &mut command_output,
                        ).await;
                    },
                },
                unloading_trigger = unloading_state.wait_for_unloading_trigger() => {
                    let Some(unloading_trigger) = unloading_trigger else {
                        break;
                    };
                    if !unloading_state.is_unload_eligible()
                        || matches!(&unloading_trigger, UnloadingTrigger::IdleTimeout)
                            && !unloading_state.should_unload_now()
                    {
                        continue;
                    }
                    if matches!(conversation.agent_status().await, AgentStatus::Running) {
                        unloading_state.note_thread_activity_observed();
                        continue;
                    }
                    if !pending_thread_unloads.begin(conversation_id).await {
                        continue;
                    }
                    if !unloading_state.is_unload_eligible() {
                        pending_thread_unloads.finish(&conversation_id).await;
                        continue;
                    }
                    let eviction_completion = match unloading_trigger {
                        UnloadingTrigger::IdleTimeout => EvictionCompletion(None),
                        UnloadingTrigger::LruPressure(completion) => completion,
                    };
                    listener_command_rx.close();
                    unload_thread_without_subscribers(
                        thread_manager.clone(),
                        outgoing_for_task.clone(),
                        pending_thread_unloads.clone(),
                        thread_state_manager.clone(),
                        thread_watch_manager.clone(),
                        thread_queue_processor.clone(),
                        conversation_id,
                        conversation.clone(),
                        eviction_completion,
                    )
                    .await;
                    break;
                }
            }
        }

        listener_command_rx.close();
        unloading_state.unregister().await;
        {
            let mut thread_state = thread_state.lock().await;
            if thread_state.listener_generation == listener_generation {
                thread_state.clear_listener();
            }
        }

        // A successful send transfers terminal delivery to this listener. Drain
        // even sends that reserved capacity just before close, but do not run a
        // command on a retired generation. Drop server-request completions before
        // awaiting response delivery so those callers can perform their cleanup.
        let mut rejected_resumes = Vec::new();
        while let Some(command) = listener_command_rx.recv().await {
            match command {
                ThreadListenerCommand::SendThreadResumeResponse(pending) => {
                    rejected_resumes.push(pending.request_id);
                }
                ThreadListenerCommand::ResolveServerRequest { .. } => {}
            }
        }
        for request_id in rejected_resumes {
            outgoing_for_task
                .send_error(
                    request_id,
                    internal_error(format!(
                        "thread {conversation_id} listener stopped before handling thread/resume; retry thread/resume"
                    )),
                )
                .await;
        }
    });
    Ok(())
}

enum ListenerWork {
    Command(Option<ThreadListenerCommand>),
    Event(Box<Result<codex_protocol::protocol::Event, CodexErr>>),
}

async fn next_listener_work(
    commands: &mut mpsc::Receiver<ThreadListenerCommand>,
    conversation: &CodexThread,
    prefer_event: bool,
) -> ListenerWork {
    let command = std::pin::pin!(commands.recv().map(ListenerWork::Command));
    let event = std::pin::pin!(conversation.next_event().map(|event| ListenerWork::Event(Box::new(event))));
    if prefer_event {
        match futures::future::select(event, command).await {
            Either::Left((work, _)) | Either::Right((work, _)) => work,
        }
    } else {
        match futures::future::select(command, event).await {
            Either::Left((work, _)) | Either::Right((work, _)) => work,
        }
    }
}

/// Processes one core event in the listener subscription order.
async fn process_thread_listener_event(
    context: &ListenerTaskContext,
    conversation_id: ThreadId,
    conversation: &Arc<CodexThread>,
    thread_state: &Arc<Mutex<ThreadState>>,
    event: codex_protocol::protocol::Event,
    command_output: &mut CommandOutputDecoder,
) {
    let (is_current_turn, summary_failed) = {
        let state = thread_state.lock().await;
        (
            state.is_current_summary_turn(&event.id),
            state
                .turn_summary_for(&event.id)
                .is_some_and(|summary| summary.last_error.is_some()),
        )
    };
    let queue_completed = is_current_turn && matches!(&event.msg, EventMsg::TurnComplete(_));
    // Canonical user completion follows committed recording in either
    // history mode. Reconcile custody off the listener's critical path.
    if matches!(
        &event.msg,
        EventMsg::ItemCompleted(completed)
            if matches!(&completed.item, codex_protocol::items::TurnItem::UserMessage(_))
    ) && let Some(queue) = &context.thread_queue_processor
    {
        queue.input_recorded(conversation_id);
    }
    let queue_paused = is_current_turn
        && (matches!(&event.msg, EventMsg::TurnAborted(_))
            || matches!(&event.msg, EventMsg::TurnComplete(completed)
            if completed.error.is_some())
            || queue_completed && summary_failed);
    // A terminal event is still real even when durable queue pause failed.
    // Deliver its normal notifications, but don't acknowledge a settled Stop.
    let queue_pause_error = if queue_paused && let Some(queue) = &context.thread_queue_processor {
        queue.pause(conversation_id, &event.id).await.err().map(|mut error| {
            error.message = format!(
                "turn ended, but queued prompts were not durably paused: {}",
                error.message
            );
            error
        })
    } else {
        None
    };
    let (active_turn_id, raw_events_enabled, reconciled_wait_items) = {
        let mut state = thread_state.lock().await;
        let reconciled_wait_items = state.track_current_turn_event_with_reconciled_wait_items(
            conversation_id,
            &event.id,
            &event.msg,
        );
        (
            state.open_turn_id().map(str::to_owned),
            state.experimental_raw_events,
            reconciled_wait_items,
        )
    };
    release_turn_start_for_event(
        &context.thread_state_manager,
        conversation_id,
        &event.id,
        &event.msg,
        active_turn_id.as_deref(),
    )
    .await;
    if matches!(&event.msg, EventMsg::RawResponseItem(_)) && !raw_events_enabled {
        return;
    }
    let (subscribed_connection_ids, experimental_api_connection_ids) = context
        .thread_state_manager
        .connection_ids_for_thread(conversation_id)
        .await;
    let thread_outgoing = ThreadScopedOutgoingMessageSender::new_with_experimental_api_connections(
        Arc::clone(&context.outgoing),
        subscribed_connection_ids,
        experimental_api_connection_ids,
        conversation_id,
    );
    for change in reconciled_wait_items {
        thread_outgoing
            .send_server_notification(ServerNotification::ItemCompleted(
                codex_app_server_protocol_types::ItemCompletedNotification {
                    thread_id: conversation_id.to_string(),
                    turn_id: change.turn_id,
                    completed_at_ms: chrono::Utc::now().timestamp_millis(),
                    item: change.item,
                },
            ))
            .await;
    }
    apply_bespoke_event_handling(
        event,
        conversation_id,
        Arc::clone(conversation),
        Arc::clone(&context.thread_manager),
        thread_outgoing,
        Arc::clone(thread_state),
        context.thread_watch_manager.clone(),
        Arc::clone(&context.thread_list_state_permit),
        queue_pause_error,
        command_output,
    )
    .await;
    if queue_completed
        && !queue_paused
        && let Some(queue) = &context.thread_queue_processor
    {
        queue.kick(conversation_id);
    }
}

pub(super) async fn wait_for_thread_shutdown(thread: &CodexThread) -> Result<(), CodexErr> {
    tokio::time::timeout(THREAD_SHUTDOWN_TIMEOUT, thread.wait_for_orderly_retirement())
        .await
        .map_err(|_| CodexErr::Fatal("thread retirement is still pending".to_string()))?
}

/// Rejection must leave a live retry owner, not just a stranded closing marker.
/// Only a successful settlement (or a fenced replacement) ends the retry.
pub(super) async fn retry_owned_thread_retirement<F, Fut>(thread_id: ThreadId, mut retire: F) -> bool
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<bool, CodexErr>>,
{
    let mut retry_delay = Duration::from_secs(1);
    loop {
        match retire().await {
            Ok(retired) => return retired,
            Err(error) => {
                warn!(%thread_id, %error, "thread retirement is unconfirmed; retaining owner for retry");
            }
        }
        tokio::time::sleep(retry_delay).await;
        retry_delay = (retry_delay * 2).min(Duration::from_secs(30));
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn finish_thread_unload(
    thread_manager: &Arc<ThreadManager>,
    outgoing: &Arc<OutgoingMessageSender>,
    pending_thread_unloads: &Arc<PendingThreadUnloads>,
    thread_state_manager: &ThreadStateManager,
    thread_watch_manager: &ThreadWatchManager,
    thread_queue_processor: Option<&ThreadQueueRequestProcessor>,
    thread_id: ThreadId,
    expected_thread: &Arc<CodexThread>,
    emit_thread_closed: bool,
    allow_confirmed_loop_failure: bool,
) -> Result<bool, CodexErr> {
    thread_manager
        .retire_thread_with_cleanup(
            thread_id,
            expected_thread,
            THREAD_SHUTDOWN_TIMEOUT,
            allow_confirmed_loop_failure,
            |removed_expected, replacement_present| async move {
                // The manager retains the existing per-ID publication lease through
                // every await, including release of the old unload marker. No global
                // thread-map lock is held while consumers or transports retire.
                if !replacement_present {
                    if let Some(queue) = thread_queue_processor {
                        queue.retire_thread(thread_id).await;
                    }
                    outgoing.forget_dynamic_tool_owner(thread_id).await;
                    outgoing.cancel_requests_for_thread(thread_id, /*error*/ None).await;
                    thread_state_manager.remove_thread_state(thread_id).await;
                    let deadline = tokio::time::Instant::now()
                        + crate::outgoing_message::RESOURCE_DELIVERY_TIMEOUT;
                    let thread_id_string = thread_id.to_string();
                    if tokio::time::timeout_at(
                        deadline,
                        thread_watch_manager.remove_thread(&thread_id_string),
                    )
                    .await
                    .is_err()
                    {
                        warn!(%thread_id, "timed out retiring thread watch state");
                    }
                    if removed_expected && emit_thread_closed {
                        // The sender owns the remaining budget and records admission or
                        // failure before this exact unload marker and registry lease are released.
                        let outcome = outgoing
                            .send_terminal_broadcast_until(
                                ServerNotification::ThreadClosed(ThreadClosedNotification {
                                    thread_id: thread_id_string,
                                }),
                                deadline,
                            )
                            .await;
                        if outcome == crate::outgoing_message::TerminalBroadcastOutcome::FailedBeforeRouteSnapshot {
                            // Retirement already committed. Do not retry against a
                            // newer set of routes or undo the thread removal.
                            warn!(%thread_id, "thread closed without broadcast admission or route retirement");
                        }
                    }
                } else {
                    warn!("thread {thread_id} was replaced before teardown finalized; preserving and rearming the replacement");
                }
                pending_thread_unloads.finish(&thread_id).await;
            },
        )
        .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn unload_thread_without_subscribers(
    thread_manager: Arc<ThreadManager>,
    outgoing: Arc<OutgoingMessageSender>,
    pending_thread_unloads: Arc<PendingThreadUnloads>,
    thread_state_manager: ThreadStateManager,
    thread_watch_manager: ThreadWatchManager,
    thread_queue_processor: Option<ThreadQueueRequestProcessor>,
    thread_id: ThreadId,
    thread: Arc<CodexThread>,
    eviction_completion: EvictionCompletion,
) {
    info!("thread {thread_id} has no subscribers and is idle; shutting down");

    // Any pending app-server -> client requests for this thread can no longer be
    // answered; cancel their callbacks before shutdown/unload.
    outgoing
        .cancel_requests_for_thread(thread_id, /*error*/ None)
        .await;
    tokio::spawn(async move {
        retry_owned_thread_retirement(thread_id, || {
            finish_thread_unload(
                &thread_manager,
                &outgoing,
                &pending_thread_unloads,
                &thread_state_manager,
                &thread_watch_manager,
                thread_queue_processor.as_ref(),
                thread_id,
                &thread,
                /*emit_thread_closed*/ true,
                /*allow_confirmed_loop_failure*/ true,
            )
        })
        .await;
        drop(eviction_completion);
    });
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn shutdown_idle_thread_for_resume(
    thread_manager: &Arc<ThreadManager>,
    outgoing: &Arc<OutgoingMessageSender>,
    pending_thread_unloads: &Arc<PendingThreadUnloads>,
    thread_state_manager: &ThreadStateManager,
    thread_watch_manager: &ThreadWatchManager,
    thread_queue_processor: Option<&ThreadQueueRequestProcessor>,
    thread_id: ThreadId,
    thread: Arc<CodexThread>,
) -> IdleThreadShutdownResult {
    if !pending_thread_unloads.begin(thread_id).await {
        return IdleThreadShutdownResult::Closing;
    }
    let thread_manager = Arc::clone(thread_manager);
    let outgoing = Arc::clone(outgoing);
    let pending_thread_unloads = Arc::clone(pending_thread_unloads);
    let thread_state_manager = thread_state_manager.clone();
    let thread_watch_manager = thread_watch_manager.clone();
    let thread_queue_processor = thread_queue_processor.cloned();
    // Once the closing marker is published, shutdown and cleanup must outlive
    // cancellation of the resume request that initiated them.
    tokio::spawn(async move {
        match finish_thread_unload(
            &thread_manager,
            &outgoing,
            &pending_thread_unloads,
            &thread_state_manager,
            &thread_watch_manager,
            thread_queue_processor.as_ref(),
            thread_id,
            &thread,
            /*emit_thread_closed*/ false,
            /*allow_confirmed_loop_failure*/ false,
        )
        .await
        {
            Ok(true) => return IdleThreadShutdownResult::ReadyForColdResume,
            Ok(false) => return IdleThreadShutdownResult::Closing,
            Err(error) => {
                warn!(%thread_id, %error, "idle-resume shutdown incomplete; retaining retirement owner");
            }
        }
        outgoing
            .cancel_requests_for_thread(thread_id, /*error*/ None)
            .await;
        tokio::spawn(async move {
            retry_owned_thread_retirement(thread_id, || {
                finish_thread_unload(
                    &thread_manager,
                    &outgoing,
                    &pending_thread_unloads,
                    &thread_state_manager,
                    &thread_watch_manager,
                    thread_queue_processor.as_ref(),
                    thread_id,
                    &thread,
                    /*emit_thread_closed*/ true,
                    /*allow_confirmed_loop_failure*/ true,
                )
            })
            .await;
        });
        IdleThreadShutdownResult::Closing
    })
    .await
    .unwrap_or_else(|error| {
        warn!("idle-resume shutdown owner failed for thread {thread_id}: {error}");
        IdleThreadShutdownResult::Closing
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_thread_listener_command(
    conversation_id: ThreadId,
    conversation: &Arc<CodexThread>,
    thread_state_manager: &ThreadStateManager,
    thread_state: &Arc<Mutex<ThreadState>>,
    thread_watch_manager: &ThreadWatchManager,
    outgoing: &Arc<OutgoingMessageSender>,
    pending_thread_unloads: &Arc<PendingThreadUnloads>,
    listener_command: ThreadListenerCommand,
) {
    match listener_command {
        ThreadListenerCommand::SendThreadResumeResponse(resume_request) => {
            handle_pending_thread_resume_request(
                conversation_id,
                conversation,
                thread_state_manager,
                thread_state,
                thread_watch_manager,
                outgoing,
                pending_thread_unloads,
                *resume_request,
            )
            .await;
        }
        ThreadListenerCommand::ResolveServerRequest {
            request_id,
            completion_tx,
        } => {
            resolve_pending_server_request(
                conversation_id,
                thread_state_manager,
                outgoing,
                request_id,
            )
            .await;
            let _ = completion_tx.send(());
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[expect(
    clippy::await_holding_invalid_type,
    reason = "Retain the listener generation guard through the live-connection claim and response enqueue"
)]
pub(super) async fn handle_pending_thread_resume_request(
    conversation_id: ThreadId,
    conversation: &Arc<CodexThread>,
    thread_state_manager: &ThreadStateManager,
    thread_state: &Arc<Mutex<ThreadState>>,
    thread_watch_manager: &ThreadWatchManager,
    outgoing: &Arc<OutgoingMessageSender>,
    pending_thread_unloads: &Arc<PendingThreadUnloads>,
    pending: crate::thread_state::PendingThreadResumeRequest,
) {
    let needs_stream_prefix = !thread_state_manager
        .subscribed_connection_ids(conversation_id)
        .await
        .contains(&pending.request_id.connection_id);
    let mut stream_prefix = Vec::new();
    let mut resume_turns = None;
    let mut listener_usage = None;
    let mut indexed_initial_page = None;
    let history_items = pending.history_items;
    let (history_items, prepared) = if let Some(history_items) = history_items {
        let (needs_index, needs_current_history) = {
            let state = thread_state.lock().await;
            state.resume_history_preparation_needs()
        };
        match tokio::task::spawn_blocking(move || {
            let prepared = crate::thread_state::ThreadState::prepare_resume_history(
                &history_items,
                needs_index,
                needs_current_history,
            );
            (Some(history_items), Some(prepared))
        })
        .await
        {
            Ok(result) => result,
            Err(error) => {
                outgoing
                    .send_error(
                        pending.request_id,
                        internal_error(format!("thread resume history task failed: {error}")),
                    )
                    .await;
                return;
            }
        }
    } else {
        (None, None)
    };
    let active_turn = {
        let mut state = thread_state.lock().await;
        if state.listener_generation != pending.listener_generation
            || state.listener_command_tx().is_none()
        {
            Err(resume_listener_changed_error(conversation_id))
        } else {
            let seeded = match prepared {
                Some(Ok(prepared)) => state.seed_resume_history_for_listener(
                    prepared,
                    pending.listener_generation,
                    pending.history_generation,
                ),
                Some(Err(error)) if pending.include_turns || pending.initial_turns_page.is_some() => {
                    drop(state);
                    outgoing.send_error(pending.request_id, internal_error(error.to_string())).await;
                    return;
                }
                Some(Err(_)) => true,
                None => state.resume_history_is_seeded_for_current_listener(),
            };
            if seeded {
                if needs_stream_prefix {
                    stream_prefix = state.active_stream_replay();
                }
                Ok(state.active_turn_snapshot())
            } else {
                Err(resume_listener_changed_error(conversation_id))
            }
        }
    };
    let active_turn = match active_turn {
        Ok(active_turn) => active_turn,
        Err(error) => {
            outgoing.send_error(pending.request_id, error).await;
            return;
        }
    };
    let history_items = history_items.unwrap_or_default();
    let listener_has_live_in_progress_turn;
    {
        // No listener event can interleave this capture and subscription commit.
        // The index preserves completed turns/items that active-prefix replay omits.
        let state = thread_state.lock().await;
        listener_has_live_in_progress_turn = state.has_live_in_progress_turn();
        if pending.include_turns {
            listener_usage = state.listener_usage();
            resume_turns = state.resume_turns_snapshot(usize::MAX, SortDirection::Asc, TurnItemsView::Full)
                .map(|page| page.turns);
        } else if let Some(params) = pending.initial_turns_page.as_ref() {
            indexed_initial_page = state.resume_turns_snapshot(
                super::thread_processor::thread_page_size(params.limit),
                params.sort_direction.unwrap_or(SortDirection::Desc),
                params.items_view.unwrap_or(TurnItemsView::Summary),
            );
        }
    }
    if (pending.include_turns && resume_turns.is_none())
        || (pending.initial_turns_page.is_some() && !pending.include_turns && indexed_initial_page.is_none())
    {
        outgoing.send_error(pending.request_id, internal_error("thread resume history index is unavailable or has partial source integrity".to_string())).await;
        return;
    }
    tracing::debug!(
        thread_id = %conversation_id,
        request_id = ?pending.request_id,
        active_turn_present = active_turn.is_some(),
        active_turn_id = ?active_turn.as_ref().map(|turn| turn.id.as_str()),
        active_turn_status = ?active_turn.as_ref().map(|turn| &turn.status),
        "composing running thread resume response"
    );
    // A listener-observed start remains live at this event boundary until that
    // listener consumes its terminal. Only persisted-only snapshots need core's
    // matching current-turn identity to distinguish them from interrupted history.
    let core_running = matches!(conversation.agent_status().await, AgentStatus::Running);
    let core_turn_id = conversation.active_turn_id().await;
    let has_live_in_progress_turn = listener_has_live_in_progress_turn
        || core_running && core_turn_id.as_deref() == active_turn.as_ref().map(|turn| turn.id.as_str());
    let live_turn_id = has_live_in_progress_turn
        .then(|| active_turn.as_ref().map(|turn| turn.id.clone()))
        .flatten();
    // Prefixes contain only events consumed by this listener generation and
    // are reset when its producer changes. Core may already be finished while
    // its terminal event is still queued: retain the listener-consistent prefix
    // until that terminal event is consumed, not merely until core becomes idle.

    let request_id = pending.request_id;
    let connection_id = request_id.connection_id;
    let thread = pending.thread_summary;
    let (mut thread, token_usage_snapshot, history_items, active_turn) = if pending.include_turns {
        // The live index already owns the response payloads. Reconstruct
        // only identities for historical token attribution, not a second
        // complete collection of command, message, and tool payloads.
        match tokio::task::spawn_blocking(move || {
            let mut thread = thread;
            let usage = if let Some(turns) = resume_turns {
                let usage = listener_usage
                    .map(|(turn_id, info)| TokenUsageReplaySnapshot { turn_id, info })
                    .or_else(|| super::token_usage_replay::snapshot_from_history(&history_items, &turns));
                thread.turns = turns;
                usage
            } else {
                populate_thread_turns_from_history_with_token_usage(
                    &mut thread,
                    &history_items,
                    active_turn.as_ref(),
                )
            };
            (thread, usage, history_items, active_turn)
        })
        .await
        {
            Ok(result) => result,
            Err(error) => {
                outgoing
                    .send_error(
                        request_id,
                        internal_error(format!("thread resume history task failed: {error}")),
                    )
                    .await;
                return;
            }
        }
    } else {
        (thread, None, history_items, active_turn)
    };

    let thread_status = thread_watch_manager
        .loaded_status_for_thread(&thread.id)
        .await;

    set_thread_status_and_interrupt_stale_turns(
        &mut thread,
        thread_status,
        live_turn_id.as_deref(),
    );
    let initial_turns_page = if let Some(mut page) = indexed_initial_page {
        super::thread_processor::normalize_thread_turns_status(&mut page.turns, live_turn_id.as_deref());
        let cursors = (|| {
            let backwards_cursor = page.turns.first()
                .map(|turn| super::thread_processor::serialize_thread_turns_cursor(&turn.id, true))
                .transpose()?;
            let next_cursor = if page.more_turns_available {
                page.turns.last()
                    .map(|turn| super::thread_processor::serialize_thread_turns_cursor(&turn.id, false))
                    .transpose()?
            } else { None };
            Ok::<_, JSONRPCErrorError>((next_cursor, backwards_cursor))
        })();
        let (next_cursor, backwards_cursor) = match cursors {
            Ok(cursors) => cursors,
            Err(error) => { outgoing.send_error(request_id, error).await; return; }
        };
        Some(codex_app_server_protocol_types::TurnsPage { data: page.turns, next_cursor, backwards_cursor })
    } else if let Some(params) = pending.initial_turns_page.as_ref() {
        let page = if pending.include_turns {
            super::thread_processor::build_thread_resume_initial_turns_page(&thread.turns, params)
        } else {
            super::thread_processor::build_thread_resume_initial_turns_page_from_history(
                &history_items,
                live_turn_id.as_deref(),
                active_turn,
                params,
            )
        };
        match page {
            Ok(page) => Some(page),
            Err(error) => {
                outgoing.send_error(request_id, error).await;
                return;
            }
        }
    } else {
        None
    };
    // A settings submission can be applied and published while the RPC
    // reads history, before this connection joins the subscriber set.
    let config_snapshot = conversation.config_snapshot().await;
    super::thread_processor::apply_live_subagent_model(&mut thread, &config_snapshot);
    let cwd = config_snapshot.cwd().clone();
    thread.cwd.clone_from(&cwd);
    let ThreadConfigSnapshot {
        model,
        service_tier,
        approval_policy,
        permission_profile,
        active_permission_profile,
        workspace_roots,
        reasoning_effort,
        originator,
        ..
    } = config_snapshot;
    let instruction_sources = conversation.legacy_instruction_sources().await;
    let active_permission_profile =
        thread_response_active_permission_profile(active_permission_profile);
    let session_id = conversation.session_configured().session_id.to_string();
    thread.session_id = session_id;

    let response = ThreadResumeResponse {
        thread,
        model,
        model_provider: OPENAI_PROVIDER_ID.to_string(),
        service_tier,
        cwd,
        runtime_workspace_roots: workspace_roots,
        instruction_sources,
        approval_policy: approval_policy.into(),
        approvals_reviewer: codex_app_server_protocol_types::ApprovalsReviewer::User,
        sandbox: None,
        permission_profile,
        active_permission_profile,
        reasoning_effort,
        initial_turns_page: initial_turns_page.map(super::thread_processor::omit_initial_turn_timing),
    };
    let committed = outgoing
        .send_resume_response_with_commit(
            request_id,
            response,
            originator,
            pending.dynamic_tool_executor.then_some(conversation_id),
            async {
                match pending_thread_unloads
                    .prepare_resume_connection(
                        thread_state_manager,
                        conversation_id,
                        connection_id,
                        thread_state,
                        pending.listener_generation,
                    )
                    .await?
                {
                    ThreadConnectionAdmission::Admitted(publish) => Ok(Some(publish)),
                    ThreadConnectionAdmission::ThreadClosing => {
                        Err(thread_closing_error(conversation_id))
                    }
                    ThreadConnectionAdmission::ConnectionClosed => {
                        tracing::debug!(
                            thread_id = %conversation_id,
                            connection_id = ?connection_id,
                            "skipping running thread resume for closed connection"
                        );
                        Ok(None)
                    }
                }
            },
        )
        .await;
    if !committed {
        return;
    }
    // Still on the listener command owner: enqueue the active prefix before
    // consuming any future suffix. These are live starts/deltas, not completed
    // history items. Existing subscribers already own their prefix.
    for notification in stream_prefix {
        outgoing
            .send_server_notification_to_connections(&[connection_id], notification)
            .await;
    }
    // Match cold resume: metadata-only resume should attach the listener without
    // paying the cost of turn reconstruction for historical usage replay.
    if let Some(token_usage_snapshot) = token_usage_snapshot {
        // Rejoining a loaded thread has the same UI contract as a cold resume, but
        // keeps the usage and its owner from the same loaded history snapshot.
        send_thread_token_usage_update_to_connection(
            outgoing,
            connection_id,
            conversation_id,
            token_usage_snapshot,
        )
        .await;
    }
    let experimental_api_enabled = thread_state_manager
        .connection_supports_experimental_api(connection_id)
        .await;
    if !outgoing
        .replay_requests_to_connection_for_thread(
            connection_id,
            conversation_id,
            experimental_api_enabled,
        )
        .await
    {
        // The resume response may already be on the wire. The replay owner
        // retires a stalled route rather than retrying a partial publication.
        return;
    }
    // App-server owns resume response and snapshot ordering, so wait until
    // replay completes before letting extensions react to the idle thread.
    conversation.emit_thread_idle_lifecycle_if_idle().await;
}

fn resume_listener_changed_error(conversation_id: ThreadId) -> JSONRPCErrorError {
    internal_error(format!(
        "thread {conversation_id} listener changed while composing resume response"
    ))
}

pub(crate) fn populate_thread_turns_from_history(
    thread: &mut Thread,
    items: &[RolloutItem],
    active_turn: Option<&Turn>,
) -> std::result::Result<(), String> {
    codex_rollout::ensure_rollout_source_integrity(items).map_err(|error| error.to_string())?;
    let mut turns = build_legacy_api_turns_from_rollout_items(items);
    if let Some(active_turn) = active_turn {
        merge_turn_history_with_active_turn(&mut turns, active_turn.clone());
    }
    thread.turns = turns;
    Ok(())
}

pub(super) fn populate_thread_turns_from_history_with_token_usage(
    thread: &mut Thread,
    items: &[RolloutItem],
    active_turn: Option<&Turn>,
) -> Option<TokenUsageReplaySnapshot> {
    let (mut turns, token_usage_replay) =
        super::token_usage_replay::build_turns_with_token_usage_replay(items);
    if let Some(active_turn) = active_turn {
        merge_turn_history_with_active_turn(&mut turns, active_turn.clone());
    }
    let token_usage_snapshot = token_usage_replay.into_snapshot(&turns);
    thread.turns = turns;
    token_usage_snapshot
}

pub(super) async fn resolve_pending_server_request(
    conversation_id: ThreadId,
    thread_state_manager: &ThreadStateManager,
    outgoing: &Arc<OutgoingMessageSender>,
    request_id: RequestId,
) {
    let thread_id = conversation_id.to_string();
    let subscribed_connection_ids = thread_state_manager
        .subscribed_connection_ids(conversation_id)
        .await;
    let outgoing = ThreadScopedOutgoingMessageSender::new(
        outgoing.clone(),
        subscribed_connection_ids,
        conversation_id,
    );
    outgoing
        .send_server_notification(ServerNotification::ServerRequestResolved(
            ServerRequestResolvedNotification {
                thread_id,
                request_id,
            },
        ))
        .await;
}

pub(super) fn merge_turn_history_with_active_turn(turns: &mut Vec<Turn>, active_turn: Turn) {
    turns.retain(|turn| turn.id != active_turn.id);
    turns.push(active_turn);
}

pub(super) fn set_thread_status_and_interrupt_stale_turns(
    thread: &mut Thread,
    loaded_status: ThreadStatus,
    live_turn_id: Option<&str>,
) {
    let has_live_in_progress_turn = live_turn_id.is_some();
    let loaded_status = match loaded_status {
        ThreadStatus::Active { active_flags, .. }
            if !has_live_in_progress_turn && active_flags.is_empty() =>
        {
            ThreadStatus::Idle
        }
        status => status,
    };
    let status = resolve_thread_status(loaded_status, has_live_in_progress_turn);
    super::thread_processor::normalize_thread_turns_status(&mut thread.turns, live_turn_id);
    thread.status = status;
}

