//! Owns which connection runs a thread's dynamic tools.

use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::atomic::Ordering;

use codex_app_server_transport::ConnectionId;
use codex_protocol::ThreadId;

use super::OutgoingMessageSender;

#[derive(Default)]
pub(super) struct DynamicToolOwners {
    pub(super) owner_by_thread: HashMap<ThreadId, ConnectionId>,
    threads_by_owner: HashMap<ConnectionId, HashSet<ThreadId>>,
}

impl DynamicToolOwners {
    pub(super) fn insert(&mut self, thread_id: ThreadId, connection_id: ConnectionId) {
        if let Some(old_owner) = self.owner_by_thread.insert(thread_id, connection_id)
            && old_owner != connection_id
        {
            remove_index_value(&mut self.threads_by_owner, &old_owner, &thread_id);
        }
        self.threads_by_owner.entry(connection_id).or_default().insert(thread_id);
    }

    pub(super) fn remove(&mut self, thread_id: &ThreadId) {
        if let Some(owner) = self.owner_by_thread.remove(thread_id) {
            remove_index_value(&mut self.threads_by_owner, &owner, thread_id);
        }
    }

    pub(super) fn remove_connection(&mut self, connection_id: ConnectionId) {
        if let Some(threads) = self.threads_by_owner.remove(&connection_id) {
            for thread_id in threads {
                self.owner_by_thread.remove(&thread_id);
            }
        }
    }
}

pub(super) fn remove_index_value<K: Eq + std::hash::Hash, V: Eq + std::hash::Hash>(
    index: &mut HashMap<K, HashSet<V>>,
    key: &K,
    value: &V,
) {
    if let Some(values) = index.get_mut(key) {
        values.remove(value);
        if values.is_empty() {
            index.remove(key);
        }
    }
}

impl OutgoingMessageSender {
    #[expect(
        clippy::await_holding_invalid_type,
        reason = "Hold active connections while registering so a closed connection cannot regain dynamic tool ownership"
    )]
    pub async fn register_dynamic_tool_owner(
        &self,
        thread_id: ThreadId,
        connection_id: ConnectionId,
    ) -> bool {
        // Share active -> owners ordering with disconnect and fresh-call routing.
        // A registration cannot recreate ownership for a closed connection.
        let active_connections = self.active_connections.lock().await;
        if !active_connections.get(&connection_id).is_some_and(|connection| {
            connection.initialized.load(Ordering::Acquire)
                && !connection.delivery_failure.is_cancelled()
        }) {
            return false;
        }
        self.dynamic_tool_owners
            .lock()
            .await
            .insert(thread_id, connection_id);
        true
    }

    pub async fn forget_dynamic_tool_owner(&self, thread_id: ThreadId) {
        self.dynamic_tool_owners.lock().await.remove(&thread_id);
    }
}
