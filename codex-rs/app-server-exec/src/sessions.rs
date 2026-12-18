use std::collections::HashMap;
use codex_app_server_rpc::outgoing_message::ConnectionId;

pub(crate) const EXEC_SESSIONS_PER_CONNECTION: usize = 128;
pub(crate) const EXEC_SESSIONS_PER_SERVER: usize = 1024;

pub(crate) trait ConnectionSessionKey: Eq + std::hash::Hash {
    fn connection_id(&self) -> ConnectionId;
}

/// Session ownership is indexed by connection so close never scans or clones
/// another connection's process keys under the shared admission lock.
pub(crate) struct ConnectionSessionMap<K, V> {
    connections: HashMap<ConnectionId, HashMap<K, V>>,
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
    pub(crate) fn contains_key(&self, key: &K) -> bool { self.get(key).is_some() }
    pub(crate) fn get(&self, key: &K) -> Option<&V> {
        self.connections.get(&key.connection_id())?.get(key)
    }
    pub(crate) fn insert(&mut self, key: K, value: V) -> Option<V> {
        let previous = self
            .connections
            .entry(key.connection_id())
            .or_default()
            .insert(key, value);
        if previous.is_none() {
            self.len += 1;
        }
        previous
    }
    pub(crate) fn remove(&mut self, key: &K) -> Option<V> {
        let connection_id = key.connection_id();
        let entries = self.connections.get_mut(&connection_id)?;
        let removed = entries.remove(key);
        if removed.is_some() {
            self.len -= 1;
        }
        if entries.is_empty() {
            self.connections.remove(&connection_id);
        }
        removed
    }
    /// Names the bound a new entry owned by `connection_id` would exceed, so an
    /// admitting caller can refuse it before registering. Server scope wins.
    pub(crate) fn admission_limit(
        &self,
        connection_id: ConnectionId,
        per_connection: usize,
        per_server: usize,
    ) -> Option<&'static str> {
        if self.len >= per_server {
            Some("server")
        } else if self
            .connections
            .get(&connection_id)
            .is_some_and(|entries| entries.len() >= per_connection)
        {
            Some("connection")
        } else {
            None
        }
    }
    pub(crate) fn connection_values_mut(
        &mut self,
        connection_id: ConnectionId,
    ) -> impl Iterator<Item = &mut V> {
        self.connections
            .get_mut(&connection_id)
            .into_iter()
            .flat_map(HashMap::values_mut)
    }
}
