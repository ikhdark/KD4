use std::collections::HashMap;
use std::sync::Arc;

use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_rpc::connection_rpc_gate::ConnectionRpcGate;
use codex_app_server_rpc::error_code::invalid_request;
use codex_app_server_rpc::outgoing_message::ConnectionId;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tokio_util::task::task_tracker::TaskTrackerToken;

const EXEC_SESSIONS_PER_CONNECTION: usize = 128;
const EXEC_SESSIONS_PER_SERVER: usize = 1024;

/// Each exec endpoint tracks its own runs, independently of the RPC waiters.
#[derive(Clone)]
pub(crate) struct ExecRunTasks(TaskTracker);

impl ExecRunTasks {
    pub(crate) fn new() -> Self {
        Self(TaskTracker::new())
    }

    /// Register under the connection fence before spawning. The token follows
    /// the run through native exit, output settlement and terminal delivery.
    pub(crate) fn register(
        &self,
        gate: &ConnectionRpcGate,
    ) -> Result<(CancellationToken, TaskTrackerToken), JSONRPCErrorError> {
        let cancellation = gate.cancellation_token().child_token();
        let owner = gate
            .try_commit(|| self.0.token())
            .ok_or_else(|| invalid_request("connection is closed"))?;
        Ok((cancellation, owner))
    }

    pub(crate) async fn drain(&self) {
        self.0.close();
        self.0.wait().await;
    }
}

pub(crate) trait ConnectionSessionKey: Clone + Eq + std::hash::Hash {
    fn connection_id(&self) -> ConnectionId;
    fn duplicate_error(&self) -> JSONRPCErrorError;
    fn capacity_error(scope: &'static str) -> JSONRPCErrorError;
}

/// Only the spawn/run owner may release a reservation, after its terminal work.
pub(crate) struct SessionReservation<K, V> {
    sessions: Arc<Mutex<ConnectionSessionMap<K, V>>>,
    key: K,
}

impl<K: ConnectionSessionKey, V> SessionReservation<K, V> {
    pub(crate) async fn acquire(
        sessions: &Arc<Mutex<ConnectionSessionMap<K, V>>>,
        gate: &ConnectionRpcGate,
        key: K,
        controls: V,
    ) -> Result<Self, JSONRPCErrorError> {
        {
            let mut map = sessions.lock().await;
            gate.try_commit(|| map.insert(&key, controls))
                .ok_or_else(|| invalid_request("connection is closed"))??;
        }
        Ok(Self {
            sessions: Arc::clone(sessions),
            key,
        })
    }

    pub(crate) async fn release(self) {
        self.sessions.lock().await.remove(&self.key);
    }
}

/// Session ownership is indexed by connection so close never scans or clones
/// another connection's process keys under the shared admission lock.
pub(crate) struct ConnectionSessionMap<K, V> {
    // A detached entry still occupies its key and both capacity limits.
    connections: HashMap<ConnectionId, HashMap<K, Option<V>>>,
    len: usize,
}

impl<K, V> Default for ConnectionSessionMap<K, V> {
    fn default() -> Self {
        Self {
            connections: HashMap::new(),
            len: 0,
        }
    }
}

impl<K: ConnectionSessionKey, V> ConnectionSessionMap<K, V> {
    pub(crate) fn active(&self, key: &K) -> Option<&V> {
        self.connections.get(&key.connection_id())?.get(key)?.as_ref()
    }

    fn insert(&mut self, key: &K, controls: V) -> Result<(), JSONRPCErrorError> {
        let connection_id = key.connection_id();
        let entries = self.connections.get(&connection_id);
        // Duplicate errors precede capacity errors; server scope wins when
        // both limits apply. Do not create a connection bucket on refusal.
        if entries.is_some_and(|entries| entries.contains_key(key)) {
            return Err(key.duplicate_error());
        }
        if self.len >= EXEC_SESSIONS_PER_SERVER {
            return Err(K::capacity_error("server"));
        }
        if entries.is_some_and(|entries| entries.len() >= EXEC_SESSIONS_PER_CONNECTION) {
            return Err(K::capacity_error("connection"));
        }
        self.connections
            .entry(connection_id)
            .or_default()
            .insert(key.clone(), Some(controls));
        self.len += 1;
        Ok(())
    }

    fn remove(&mut self, key: &K) {
        let connection_id = key.connection_id();
        let Some(entries) = self.connections.get_mut(&connection_id) else {
            return;
        };
        let removed = entries.remove(key);
        if removed.is_some() {
            self.len -= 1;
        }
        if entries.is_empty() {
            self.connections.remove(&connection_id);
        }
    }

    /// Take control endpoints once, without releasing the owning runs' keys.
    pub(crate) fn detach_controls(
        &mut self,
        connection_id: ConnectionId,
    ) -> impl Iterator<Item = V> {
        self.connections
            .get_mut(&connection_id)
            .into_iter()
            .flat_map(HashMap::values_mut)
            .filter_map(Option::take)
    }
}
