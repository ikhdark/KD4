use super::ThreadState;
use super::ThreadStateManager;
use super::ThreadStateManagerInner;
use codex_app_server_rpc::connection_session::ConnectionSessionState;
use codex_core::CodexThread;
use codex_core::OUT_OF_BAND_LEASE_EXISTS;
use codex_core::OutOfBandElicitationLeaseId;
use codex_protocol::ThreadId;
use codex_protocol::error::CodexErr;
use codex_protocol::error::Result as CodexResult;
use crate::outgoing_message::ConnectionId;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::Ordering;
use tokio::sync::Mutex;
use tokio::sync::watch;

const LEASE_RELEASED_EARLY: &str = "elicitation lease was released before dispatch quiesced";

pub(super) struct ThreadEntry {
    state: Arc<Mutex<ThreadState>>,
    connection_ids: HashSet<ConnectionId>,
    has_connections_watcher: watch::Sender<bool>,
}

impl Default for ThreadEntry {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(ThreadState::default())),
            connection_ids: HashSet::new(),
            has_connections_watcher: watch::channel(false).0,
        }
    }
}

impl ThreadEntry {
    fn update_has_connections(&self) {
        let _ = self.has_connections_watcher.send_if_modified(|current| {
            let prev = *current;
            *current = !self.connection_ids.is_empty();
            prev != *current
        });
    }
}

/// Retains the subscription index fence until the resume response is enqueued.
pub(crate) struct ResumeSubscriptionFence {
    _state: tokio::sync::OwnedMutexGuard<ThreadStateManagerInner>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct OutOfBandElicitationLeaseKey {
    connection_id: ConnectionId,
    lease_id: String,
}

impl OutOfBandElicitationLeaseKey {
    pub(crate) fn new(connection_id: ConnectionId, lease_id: String) -> Self {
        Self {
            connection_id,
            lease_id,
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct ConnectionCapabilities {
    pub(crate) request_attestation: bool,
    pub(crate) experimental_api: bool,
}

fn core_lease_id(lease: &OutOfBandElicitationLeaseKey) -> OutOfBandElicitationLeaseId {
    OutOfBandElicitationLeaseId::new(lease.connection_id.0, lease.lease_id.clone())
}

fn release_out_of_band_elicitation_leases(
    leases: impl IntoIterator<Item = (OutOfBandElicitationLeaseKey, Weak<CodexThread>)>,
) {
    for (lease, thread) in leases {
        if let Some(thread) = thread.upgrade() {
            thread.release_out_of_band_elicitation_lease(&core_lease_id(&lease));
        }
    }
}

fn release_out_of_band_elicitation_leases_for_connection(
    state: &mut ThreadStateManagerInner,
    thread_id: ThreadId,
    connection_id: ConnectionId,
) {
    let mut removed = Vec::new();
    let mut remove_thread_entry = false;
    if let Some(leases) = state.out_of_band_elicitation_leases.get_mut(&thread_id) {
        let lease_keys = leases
            .keys()
            .filter(|lease| lease.connection_id == connection_id)
            .cloned()
            .collect::<Vec<_>>();
        for lease in lease_keys {
            if let Some(thread) = leases.remove(&lease) {
                removed.push((lease, thread));
            }
        }
        remove_thread_entry = leases.is_empty();
    }
    if remove_thread_entry {
        state.out_of_band_elicitation_leases.remove(&thread_id);
    }
    release_out_of_band_elicitation_leases(removed);
}

fn release_all_out_of_band_elicitation_leases_for_connection(
    state: &mut ThreadStateManagerInner,
    connection_id: ConnectionId,
) {
    let thread_ids = state
        .out_of_band_elicitation_leases
        .keys()
        .copied()
        .collect::<Vec<_>>();
    for thread_id in thread_ids {
        release_out_of_band_elicitation_leases_for_connection(state, thread_id, connection_id);
    }
}

impl ThreadStateManager {
    pub(crate) async fn connection_initialized(
        &self,
        connection_id: ConnectionId,
        session: &ConnectionSessionState,
        publish_ready: impl FnOnce(),
    ) {
        let capabilities = ConnectionCapabilities {
            request_attestation: session.request_attestation(),
            experimental_api: session.experimental_api_enabled(),
        };
        let mut state = self.state.lock().await;
        session.rpc_gate.try_commit(|| {
            let previous = state.live_connections.insert(connection_id, capabilities);
            self.track_attestation_capable_connection(
                previous.is_some_and(|previous| previous.request_attestation),
                capabilities.request_attestation,
            );
            publish_ready();
        });
    }

    fn track_attestation_capable_connection(&self, was_capable: bool, is_capable: bool) {
        match (was_capable, is_capable) {
            (false, true) => {
                self.attestation_capable_connections
                    .fetch_add(1, Ordering::SeqCst);
            }
            (true, false) => {
                self.attestation_capable_connections
                    .fetch_sub(1, Ordering::SeqCst);
            }
            _ => {}
        }
    }

    pub(crate) fn has_attestation_capable_connection(&self) -> bool {
        self.attestation_capable_connections.load(Ordering::SeqCst) > 0
    }

    /// Publish synchronous connection-owned bookkeeping under the same admission
    /// lock that removes a connection. The callback must not perform I/O or await.
    pub(crate) async fn with_live_connection<T>(
        &self,
        connection_id: ConnectionId,
        publish: impl FnOnce() -> T,
    ) -> Option<T> {
        let state = self.state.lock().await;
        state.live_connections.contains_key(&connection_id).then(publish)
    }

    pub(crate) async fn acquire_out_of_band_elicitation_lease(
        &self,
        thread_id: ThreadId,
        lease: OutOfBandElicitationLeaseKey,
        thread: &Arc<CodexThread>,
        hold_dispatch: bool,
    ) -> CodexResult<i64> {
        let count = {
            let mut state = self.state.lock().await;
            if !state.live_connections.contains_key(&lease.connection_id) {
                return Err(CodexErr::InvalidRequest(
                    "connection is no longer active".to_string(),
                ));
            }

            let leases = state
                .out_of_band_elicitation_leases
                .entry(thread_id)
                .or_default();
            if leases.contains_key(&lease) {
                return Err(CodexErr::InvalidRequest(
                    OUT_OF_BAND_LEASE_EXISTS.to_string(),
                ));
            }

            let count = thread.acquire_out_of_band_elicitation_lease(core_lease_id(&lease), hold_dispatch)?;
            leases.insert(lease.clone(), Arc::downgrade(thread));
            count
        };
        if hold_dispatch {
            if !thread.wait_for_pending_dispatches(&core_lease_id(&lease)).await {
                return Err(CodexErr::InvalidRequest(LEASE_RELEASED_EARLY.to_string()));
            }
            let state = self.state.lock().await;
            if !state.live_connections.contains_key(&lease.connection_id)
                || !state.out_of_band_elicitation_leases.get(&thread_id).is_some_and(|leases| leases.contains_key(&lease))
                || !thread.has_out_of_band_elicitation_lease(&core_lease_id(&lease))
            {
                return Err(CodexErr::InvalidRequest(LEASE_RELEASED_EARLY.to_string()));
            }
        }
        Ok(count)
    }

    pub(crate) async fn release_out_of_band_elicitation_lease(
        &self,
        thread_id: ThreadId,
        lease: &OutOfBandElicitationLeaseKey,
    ) -> Option<i64> {
        let mut state = self.state.lock().await;
        let entry = state
            .out_of_band_elicitation_leases
            .get_mut(&thread_id)
            .and_then(|leases| leases.remove(lease));
        if state
            .out_of_band_elicitation_leases
            .get(&thread_id)
            .is_some_and(HashMap::is_empty)
        {
            state.out_of_band_elicitation_leases.remove(&thread_id);
        }

        entry.map(|thread| {
            thread.upgrade().map_or(0, |thread| {
                thread.release_out_of_band_elicitation_lease(&core_lease_id(lease))
            })
        })
    }

    pub(crate) async fn clear_all_out_of_band_elicitation_leases(&self) {
        let mut state = self.state.lock().await;
        let leases = std::mem::take(&mut state.out_of_band_elicitation_leases);
        release_out_of_band_elicitation_leases(leases.into_values().flatten());
    }


    pub(crate) async fn attestation_capable_connections_for_thread(
        &self,
        thread_id: ThreadId,
    ) -> Vec<ConnectionId> {
        let state = self.state.lock().await;
        let Some(thread) = state.threads.get(&thread_id) else {
            return Vec::new();
        };
        let mut connection_ids = thread
            .connection_ids
            .iter()
            .filter_map(|connection_id| {
                state
                    .live_connections
                    .get(connection_id)?
                    .request_attestation
                    .then_some(*connection_id)
            })
            .collect::<Vec<_>>();
        connection_ids.sort_by_key(|connection_id| connection_id.0);
        connection_ids
    }


    pub(crate) async fn wait_for_thread_subscriber(&self, thread_id: ThreadId) {
        let mut has_connections = {
            let mut state = self.state.lock().await;
            state
                .threads
                .entry(thread_id)
                .or_default()
                .has_connections_watcher
                .subscribe()
        };
        while !*has_connections.borrow_and_update() {
            if has_connections.changed().await.is_err() {
                break;
            }
        }
    }

    pub(crate) async fn subscribed_thread_ids(&self) -> HashSet<ThreadId> {
        self.state
            .lock()
            .await
            .thread_ids_by_connection
            .values()
            .flatten()
            .copied()
            .collect()
    }

    pub(crate) async fn subscribed_connection_ids(&self, thread_id: ThreadId) -> Vec<ConnectionId> {
        let state = self.state.lock().await;
        state
            .threads
            .get(&thread_id)
            .map(|thread_entry| thread_entry.connection_ids.iter().copied().collect())
            .unwrap_or_default()
    }

    pub(crate) async fn connection_ids_for_thread(
        &self,
        thread_id: ThreadId,
    ) -> (Vec<ConnectionId>, Vec<ConnectionId>) {
        let state = self.state.lock().await;
        let Some(thread_entry) = state.threads.get(&thread_id) else {
            return (Vec::new(), Vec::new());
        };
        let subscribed = thread_entry
            .connection_ids
            .iter()
            .copied()
            .collect::<Vec<_>>();
        let experimental = thread_entry
            .connection_ids
            .iter()
            .filter_map(|connection_id| {
                state
                    .live_connections
                    .get(connection_id)
                    .is_some_and(|capabilities| capabilities.experimental_api)
                    .then_some(*connection_id)
            })
            .collect();
        (subscribed, experimental)
    }

    pub(crate) async fn connection_supports_experimental_api(
        &self,
        connection_id: ConnectionId,
    ) -> bool {
        self.state
            .lock()
            .await
            .live_connections
            .get(&connection_id)
            .is_some_and(|capabilities| capabilities.experimental_api)
    }


    pub(crate) async fn thread_state(&self, thread_id: ThreadId) -> Arc<Mutex<ThreadState>> {
        let mut state = self.state.lock().await;
        state.threads.entry(thread_id).or_default().state.clone()
    }

    /// Read-only history access must not create a lifecycle entry without a
    /// listener/subscription owner to dispose of it.
    pub(crate) async fn existing_thread_state(
        &self,
        thread_id: ThreadId,
    ) -> Option<Arc<Mutex<ThreadState>>> {
        self.state
            .lock()
            .await
            .threads
            .get(&thread_id)
            .map(|entry| Arc::clone(&entry.state))
    }

    pub(crate) async fn remove_thread_state(&self, thread_id: ThreadId) {
        let thread_state = {
            let mut state = self.state.lock().await;
            let thread_state = state
                .threads
                .remove(&thread_id)
                .map(|thread_entry| thread_entry.state);
            state.thread_ids_by_connection.retain(|_, thread_ids| {
                thread_ids.remove(&thread_id);
                !thread_ids.is_empty()
            });
            if let Some(leases) = state.out_of_band_elicitation_leases.remove(&thread_id) {
                release_out_of_band_elicitation_leases(leases);
            }
            state.in_flight_turn_starts.remove(&thread_id);
            state.in_flight_client_submissions.remove(&thread_id);
            state.in_flight_turn_requests.remove(&thread_id);
            if let Some(cancellation) = state.turn_start_cancellation.remove(&thread_id) {
                cancellation.cancel();
            }
            state
                .in_flight_tasks
                .retain(|_, entry| entry.thread_id != thread_id);
            thread_state
        };
        if let Some(thread_state) = thread_state {
            let mut thread_state = thread_state.lock().await;
            tracing::debug!(target: "codex_app_server_handlers::thread_state",
                thread_id = %thread_id,
                listener_generation = thread_state.listener_generation,
                had_listener = thread_state.listener_cancellation.is_some(),
                had_active_turn = thread_state.active_turn_id().is_some(),
                "clearing thread listener during thread-state teardown"
            );
            thread_state.clear_listener();
        }
    }

    pub(crate) async fn clear_all_listeners(&self) {
        let thread_states = {
            let state = self.state.lock().await;
            state
                .threads
                .iter()
                .map(|(thread_id, thread_entry)| (*thread_id, thread_entry.state.clone()))
                .collect::<Vec<_>>()
        };

        for (thread_id, thread_state) in thread_states {
            let mut thread_state = thread_state.lock().await;
            tracing::debug!(target: "codex_app_server_handlers::thread_state",
                thread_id = %thread_id,
                listener_generation = thread_state.listener_generation,
                had_listener = thread_state.listener_cancellation.is_some(),
                had_active_turn = thread_state.active_turn_id().is_some(),
                "clearing thread listener during app-server shutdown"
            );
            thread_state.clear_listener();
        }
    }

    pub(crate) async fn unsubscribe_connection_from_thread(
        &self,
        thread_id: ThreadId,
        connection_id: ConnectionId,
    ) -> bool {
        {
            let mut state = self.state.lock().await;
            if !state.threads.contains_key(&thread_id) {
                return false;
            }

            if !state
                .thread_ids_by_connection
                .get(&connection_id)
                .is_some_and(|thread_ids| thread_ids.contains(&thread_id))
            {
                return false;
            }

            if let Some(thread_ids) = state.thread_ids_by_connection.get_mut(&connection_id) {
                thread_ids.remove(&thread_id);
                if thread_ids.is_empty() {
                    state.thread_ids_by_connection.remove(&connection_id);
                }
            }
            if let Some(thread_entry) = state.threads.get_mut(&thread_id) {
                thread_entry.connection_ids.remove(&connection_id);
                thread_entry.update_has_connections();
            }
            release_out_of_band_elicitation_leases_for_connection(
                &mut state,
                thread_id,
                connection_id,
            );
        };

        true
    }


    pub(crate) async fn try_ensure_connection_subscribed(
        &self,
        thread_id: ThreadId,
        connection_id: ConnectionId,
        experimental_raw_events: bool,
    ) -> Option<Arc<Mutex<ThreadState>>> {
        let thread_state = {
            let mut state = self.state.lock().await;
            if !state.live_connections.contains_key(&connection_id) {
                return None;
            }
            state
                .thread_ids_by_connection
                .entry(connection_id)
                .or_default()
                .insert(thread_id);
            let thread_entry = state.threads.entry(thread_id).or_default();
            thread_entry.connection_ids.insert(connection_id);
            thread_entry.update_has_connections();
            thread_entry.state.clone()
        };
        {
            let mut thread_state_guard = thread_state.lock().await;
            if experimental_raw_events {
                thread_state_guard.experimental_raw_events = true;
            }
        }
        Some(thread_state)
    }

    pub(crate) async fn prepare_connection_subscription(
        &self,
        thread_id: ThreadId,
        connection_id: ConnectionId,
        listener: &Mutex<ThreadState>,
    ) -> Result<Option<impl FnOnce() -> ResumeSubscriptionFence + use<>>, ()> {
        let mut state = Arc::clone(&self.state).lock_owned().await;
        if !state.live_connections.contains_key(&connection_id) {
            return Ok(None);
        }
        // A retired listener's state can still be locked by its old worker.
        // Do not recreate a removed entry or subscribe to a replacement.
        if !state
            .threads
            .get(&thread_id)
            .is_some_and(|entry| std::ptr::eq(entry.state.as_ref(), listener))
        {
            return Err(());
        }
        Ok(Some(move || {
            state
                .thread_ids_by_connection
                .entry(connection_id)
                .or_default()
                .insert(thread_id);
            let thread_entry = state.threads.entry(thread_id).or_default();
            thread_entry.connection_ids.insert(connection_id);
            thread_entry.update_has_connections();
            ResumeSubscriptionFence { _state: state }
        }))
    }

    pub(crate) async fn remove_connection(&self, connection_id: ConnectionId) -> Vec<ThreadId> {
        {
            let mut state = self.state.lock().await;
            if let Some(capabilities) = state.live_connections.remove(&connection_id) {
                self.track_attestation_capable_connection(capabilities.request_attestation, false);
            }
            release_all_out_of_band_elicitation_leases_for_connection(&mut state, connection_id);
            let thread_ids = state
                .thread_ids_by_connection
                .remove(&connection_id)
                .unwrap_or_default();
            for thread_id in &thread_ids {
                if let Some(thread_entry) = state.threads.get_mut(thread_id) {
                    thread_entry.connection_ids.remove(&connection_id);
                    thread_entry.update_has_connections();
                }
            }
            thread_ids
                .into_iter()
                .filter(|thread_id| {
                    state
                        .threads
                        .get(thread_id)
                        .is_some_and(|thread_entry| thread_entry.connection_ids.is_empty())
                })
                .collect::<Vec<_>>()
        }
    }

    pub(crate) async fn subscribe_to_has_connections(
        &self,
        thread_id: ThreadId,
    ) -> Option<watch::Receiver<bool>> {
        let state = self.state.lock().await;
        state
            .threads
            .get(&thread_id)
            .map(|thread_entry| thread_entry.has_connections_watcher.subscribe())
    }
}
