//! Owns thread subscriber membership and its atomic resume admission fence.
use super::ThreadState;
use super::ThreadStateManager;
use super::ThreadStateManagerInner;
use codex_app_server_rpc::connection_session::ConnectionSessionState;
use codex_protocol::ThreadId;
use crate::outgoing_message::ConnectionId;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tokio::sync::Mutex;
use tokio::sync::watch;

/// A replacement stream opens at most moments after the stream it replaces has closed.
const KEPT_CLOSED_SUBSCRIPTIONS: usize = 16;

/// Why a connection receives a thread's events.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum SubscriptionKind {
    /// The client started, resumed or forked the thread, which keeps it loaded.
    Requested,
    /// The server attached the client to an agent that it did not ask for. The client still
    /// receives every event, but the agent may unload once it is idle.
    Automatic,
}

pub(super) struct ThreadEntry {
    state: Arc<Mutex<ThreadState>>,
    connection_ids: HashSet<ConnectionId>,
    automatic_connection_ids: HashSet<ConnectionId>,
    has_connections_watcher: watch::Sender<bool>,
    kept_loaded_watcher: watch::Sender<bool>,
}

impl Default for ThreadEntry {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(ThreadState::default())),
            connection_ids: HashSet::new(),
            automatic_connection_ids: HashSet::new(),
            has_connections_watcher: watch::channel(false).0,
            kept_loaded_watcher: watch::channel(false).0,
        }
    }
}

impl ThreadEntry {
    fn subscribe(&mut self, connection_id: ConnectionId, kind: SubscriptionKind) -> bool {
        let newly_subscribed = self.connection_ids.insert(connection_id);
        match kind {
            SubscriptionKind::Requested => {
                self.automatic_connection_ids.remove(&connection_id);
            }
            SubscriptionKind::Automatic if newly_subscribed => {
                self.automatic_connection_ids.insert(connection_id);
            }
            SubscriptionKind::Automatic => {}
        }
        self.publish_connections();
        newly_subscribed
    }

    fn unsubscribe(&mut self, connection_id: ConnectionId) {
        self.connection_ids.remove(&connection_id);
        self.automatic_connection_ids.remove(&connection_id);
        self.publish_connections();
    }

    fn publish_connections(&self) {
        let publish = |watcher: &watch::Sender<bool>, value: bool| {
            watcher.send_if_modified(|current| std::mem::replace(current, value) != value);
        };
        publish(&self.has_connections_watcher, !self.connection_ids.is_empty());
        // Automatic members are a subset of all members.
        publish(
            &self.kept_loaded_watcher,
            self.connection_ids.len() > self.automatic_connection_ids.len(),
        );
    }
}

/// Retains the subscription index fence until the resume response is enqueued.
pub(crate) struct ResumeSubscriptionFence {
    _state: tokio::sync::OwnedMutexGuard<ThreadStateManagerInner>,
    pub(crate) newly_subscribed: bool,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct ConnectionCapabilities {
    pub(crate) request_attestation: bool,
    pub(crate) experimental_api: bool,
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

    /// A client that opens a new stream does not subscribe again to the
    /// turns its old stream was following, so it would never learn that they
    /// ended. Carry over that one notice, not the subscription.
    pub(crate) async fn inherit_running_turn_ends(
        &self,
        predecessor: ConnectionId,
        successor: ConnectionId,
    ) {
        let candidates = {
            let state = self.state.lock().await;
            let subscribed = state
                .thread_ids_by_connection
                .get(&predecessor)
                .or_else(|| {
                    state.closed_subscriptions.iter().find_map(|(closed, thread_ids)| {
                        (*closed == predecessor).then_some(thread_ids)
                    })
                })
                .into_iter()
                .flatten();
            let inherited = state.inherited_turn_ends.get(&predecessor).into_iter().flatten();
            subscribed
                .map(|thread_id| (*thread_id, None))
                .chain(inherited.map(|thread_id| (*thread_id, Some(predecessor))))
                .filter_map(|(thread_id, inherited_from)| {
                    let thread = state.threads.get(&thread_id)?;
                    Some((thread_id, inherited_from, Arc::clone(&thread.state)))
                })
                .collect::<Vec<_>>()
        };
        // Resume takes the manager lock while it holds a thread's state. Never
        // wait for a thread's state while holding the manager lock.
        let mut owed = HashSet::new();
        for (thread_id, inherited_from, thread_state) in candidates {
            if thread_state.lock().await.inherit_turn_ends(inherited_from, successor) {
                owed.insert(thread_id);
            }
        }
        if owed.is_empty() {
            return;
        }
        tracing::info!(target: "codex_app_server_handlers::thread_state",
            ?predecessor, ?successor, threads = owed.len(),
            "replacement stream inherits the end of running turns"
        );
        let mut state = self.state.lock().await;
        if state.live_connections.contains_key(&successor) {
            state.inherited_turn_ends.entry(successor).or_default().extend(owed);
        }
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

    /// The threads that the client itself opened, without the agents it was attached to.
    pub(crate) async fn opened_thread_ids(&self, connection_id: ConnectionId) -> HashSet<ThreadId> {
        let state = self.state.lock().await;
        let subscribed = state.thread_ids_by_connection.get(&connection_id).into_iter().flatten();
        subscribed
            .filter(|thread_id| {
                state.threads.get(thread_id).is_some_and(|thread| {
                    !thread.automatic_connection_ids.contains(&connection_id)
                })
            })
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
                thread_entry.unsubscribe(connection_id);
            }
        };

        true
    }


    pub(crate) async fn try_ensure_connection_subscribed(
        &self,
        thread_id: ThreadId,
        connection_id: ConnectionId,
        experimental_raw_events: bool,
        kind: SubscriptionKind,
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
            thread_entry.subscribe(connection_id, kind);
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
            let newly_subscribed =
                thread_entry.subscribe(connection_id, SubscriptionKind::Requested);
            ResumeSubscriptionFence { _state: state, newly_subscribed }
        }))
    }

    pub(crate) async fn remove_connection(&self, connection_id: ConnectionId) -> Vec<ThreadId> {
        {
            let mut state = self.state.lock().await;
            if let Some(capabilities) = state.live_connections.remove(&connection_id) {
                self.track_attestation_capable_connection(capabilities.request_attestation, false);
            }
            state.inherited_turn_ends.remove(&connection_id);
            let thread_ids = state
                .thread_ids_by_connection
                .remove(&connection_id)
                .unwrap_or_default();
            for thread_id in &thread_ids {
                if let Some(thread_entry) = state.threads.get_mut(thread_id) {
                    thread_entry.unsubscribe(connection_id);
                }
            }
            if !thread_ids.is_empty() {
                state.closed_subscriptions.push_back((connection_id, thread_ids.clone()));
                if state.closed_subscriptions.len() > KEPT_CLOSED_SUBSCRIPTIONS {
                    state.closed_subscriptions.pop_front();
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

    /// Whether some client asked for this thread, so that it must stay loaded.
    pub(crate) async fn subscribe_to_kept_loaded(
        &self,
        thread_id: ThreadId,
    ) -> Option<watch::Receiver<bool>> {
        let state = self.state.lock().await;
        state
            .threads
            .get(&thread_id)
            .map(|thread_entry| thread_entry.kept_loaded_watcher.subscribe())
    }
}
