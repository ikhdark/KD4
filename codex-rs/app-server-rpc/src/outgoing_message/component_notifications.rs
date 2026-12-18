use super::OutgoingEnvelope;
use super::OutgoingMessageSender;
use super::RESOURCE_DELIVERY_TIMEOUT;
use super::ThreadScopedOutgoingMessageSender;
use super::remove_index_value;
use std::collections::HashMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use codex_app_server_protocol_types::ServerNotification;
use tokio_util::sync::CancellationToken;
use tracing::warn;
use codex_app_server_transport::ConnectionId;
use codex_app_server_transport::OutgoingMessage;

#[derive(Default)]
pub(super) struct ComponentNotificationCache {
    entries: HashMap<ConnectionId, HashMap<ComponentNotificationKey, ComponentNotificationEntry>>,
    connections_by_thread: HashMap<String, HashSet<ConnectionId>>,
}

#[derive(Default)]
struct ComponentNotificationEntry {
    committed: Option<Arc<ServerNotification>>,
    pending: Option<ComponentNotificationPublication>,
}

struct ComponentNotificationPublication {
    // Replacing or discarding the pending entry wakes its capacity waiter.
    _retire: tokio_util::sync::DropGuard,
    identity: Arc<()>,
    notification: Arc<ServerNotification>,
}

struct ComponentNotificationOwner<'a> {
    cache: &'a StdMutex<ComponentNotificationCache>,
    connection_id: ConnectionId,
    key_and_identity: Option<(ComponentNotificationKey, Arc<()>)>,
    generation: CancellationToken,
}

impl Drop for ComponentNotificationOwner<'_> {
    fn drop(&mut self) {
        let Some((key, identity)) = &self.key_and_identity else { return };
        self.cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove_pending(self.connection_id, key, identity);
    }
}

#[derive(Clone, Eq, Hash, PartialEq)]
enum ComponentNotificationKey {
    TokenUsage(String),
    RateLimits(String),
}

impl ComponentNotificationKey {
    fn new(notification: &ServerNotification) -> Option<Self> {
        match notification {
            ServerNotification::ThreadTokenUsageUpdated(notification) => {
                Some(Self::TokenUsage(notification.thread_id.clone()))
            }
            ServerNotification::AccountRateLimitsUpdated(notification) => {
                let family = notification.rate_limits.limit_id.as_deref().map(str::trim)
                    .filter(|id| !id.is_empty()).unwrap_or("codex")
                    .to_ascii_lowercase().replace('-', "_");
                Some(Self::RateLimits(family))
            }
            _ => None,
        }
    }
}

fn component_values_equal(left: &ServerNotification, right: &ServerNotification) -> bool {
    match (left, right) {
        (ServerNotification::ThreadTokenUsageUpdated(left), ServerNotification::ThreadTokenUsageUpdated(right)) => left == right,
        (ServerNotification::AccountRateLimitsUpdated(left), ServerNotification::AccountRateLimitsUpdated(right)) => left.rate_limits == right.rate_limits,
        _ => false,
    }
}

impl ComponentNotificationCache {
    fn begin_publication<'a>(
        &mut self,
        cache: &'a StdMutex<Self>,
        connection_id: ConnectionId,
        notification: &ServerNotification,
        force: bool,
        snapshot: &mut Option<Arc<ServerNotification>>,
    ) -> Option<ComponentNotificationOwner<'a>> {
        let generation = CancellationToken::new();
        let Some(key) = ComponentNotificationKey::new(notification) else {
            return Some(ComponentNotificationOwner {
                cache,
                connection_id,
                key_and_identity: None,
                generation,
            });
        };
        let entry = self.entries.entry(connection_id).or_default().entry(key.clone()).or_default();
        if !force {
            if entry.pending.as_ref().is_some_and(|pending| {
                component_values_equal(&pending.notification, notification)
            }) {
                // Preserve the existing waiting owner and deadline, including a forced
                // snapshot that the attaching peer's lifecycle is still awaiting.
                return None;
            }
            if entry.committed.as_ref().is_some_and(|committed| {
                component_values_equal(committed, notification)
            }) {
                // A return to the committed value supersedes any pending distinct value.
                entry.pending.take();
                return None;
            }
        }
        let identity = Arc::new(());
        let notification = snapshot.get_or_insert_with(|| Arc::new(notification.clone()));
        entry.pending = Some(ComponentNotificationPublication {
            _retire: generation.clone().drop_guard(),
            identity: Arc::clone(&identity),
            notification: Arc::clone(notification),
        });
        if let ComponentNotificationKey::TokenUsage(thread_id) = &key {
            self.connections_by_thread.entry(thread_id.clone()).or_default().insert(connection_id);
        }
        Some(ComponentNotificationOwner {
            cache,
            connection_id,
            key_and_identity: Some((key, identity)),
            generation,
        })
    }

    fn record_publication(&mut self, owner: &ComponentNotificationOwner<'_>) {
        if let Some((key, _)) = &owner.key_and_identity
            && let Some(entry) = self.entries.get_mut(&owner.connection_id).and_then(|entries| entries.get_mut(key))
            && let Some(published) = entry.pending.take()
        {
            entry.committed = Some(published.notification);
        }
    }

    fn remove_pending(
        &mut self,
        connection_id: ConnectionId,
        key: &ComponentNotificationKey,
        identity: &Arc<()>,
    ) {
        if let Some(entries) = self.entries.get_mut(&connection_id)
            && let Some(entry) = entries.get_mut(key)
            && entry.pending.as_ref().is_some_and(|pending| {
                Arc::ptr_eq(&pending.identity, identity)
            })
        {
            entry.pending.take();
            if entry.committed.is_none() {
                entries.remove(key);
                if entries.is_empty() {
                    self.entries.remove(&connection_id);
                }
                if let ComponentNotificationKey::TokenUsage(thread_id) = key {
                    remove_index_value(&mut self.connections_by_thread, thread_id, &connection_id);
                }
            }
        }
    }

    pub(super) fn remove_connection(&mut self, connection_id: ConnectionId) {
        if let Some(entries) = self.entries.remove(&connection_id) {
            for key in entries.into_keys() {
                if let ComponentNotificationKey::TokenUsage(thread_id) = key {
                    remove_index_value(&mut self.connections_by_thread, &thread_id, &connection_id);
                }
            }
        }
    }

    pub(super) fn remove_thread(&mut self, thread_id: &str) {
        if let Some(connections) = self.connections_by_thread.remove(thread_id) {
            let key = ComponentNotificationKey::TokenUsage(thread_id.to_owned());
            for connection_id in connections {
                if let Some(entries) = self.entries.get_mut(&connection_id) {
                    entries.remove(&key);
                    if entries.is_empty() {
                        self.entries.remove(&connection_id);
                    }
                }
            }
        }
    }
}

impl ThreadScopedOutgoingMessageSender {
    pub async fn send_component_notification_if_changed(
        &self,
        notification: ServerNotification,
    ) {
        if self
            .outgoing
            .send_component_notification_to_connections(
                self.connection_ids.as_slice(),
                &notification,
                false,
            )
            .await
        {
            self.outgoing
                .analytics_events_client
                .track_notification(&notification);
        }
    }
}

impl OutgoingMessageSender {
    async fn send_component_notification_to_connections(
        &self,
        connection_ids: &[ConnectionId],
        notification: &ServerNotification,
        force: bool,
    ) -> bool {
        // Register every live recipient before awaiting capacity. A later update
        // to c2 supersedes this publication even if c1 stalls the fanout first.
        // Use the same active -> cache lock order for registration, publication
        // and failure; generation retirement and route failure are one decision.
        let targets = {
            let active = self.active_connections.lock().await;
            let mut cache = self.component_notification_cache.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut snapshot = None;
            let mut seen = HashSet::new();
            connection_ids.iter().filter_map(|&id| {
                let connection = active.get(&id)?;
                if connection.delivery_failure.is_cancelled() || !seen.insert(id) {
                    return None;
                }
                let owner = cache.begin_publication(&self.component_notification_cache, id, notification, force, &mut snapshot)?;
                Some((id, connection.delivery_route(), owner))
            }).collect::<Vec<_>>()
        };
        let deadline = tokio::time::Instant::now() + RESOURCE_DELIVERY_TIMEOUT;
        let mut published = false;
        for (connection_id, route, owner) in targets {
            let permit = tokio::select! {
                biased;
                _ = owner.generation.cancelled() => continue,
                _ = route.failed.cancelled() => continue,
                _ = self.delivery_shutdown.cancelled() => break,
                result = tokio::time::timeout_at(deadline, self.notification_sender().reserve()) => {
                    result.ok().and_then(std::result::Result::ok)
                }
            };
            let message = permit.as_ref().map(|_| OutgoingMessage::AppServerNotification(notification.clone()));
            let active = self.active_connections.lock().await;
            let mut cache = self.component_notification_cache.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !route.is_current(active.get(&connection_id))
                || self.delivery_shutdown.is_cancelled()
                || owner.generation.is_cancelled()
            {
                continue;
            }
            match (permit, message) {
                (Some(permit), Some(message)) if tokio::time::Instant::now() < deadline => {
                    permit.send(OutgoingEnvelope::ToConnection {
                        connection_id,
                        message,
                        write_complete_tx: None,
                    });
                    cache.record_publication(&owner);
                    published = true;
                }
                _ => {
                    warn!(target: "codex_app_server_rpc::outgoing_message", ?connection_id, "component notification delivery failed or exceeded its budget");
                    route.fail();
                }
            }
        }
        published
    }

    pub async fn send_initial_component_notification_to_connection(
        &self,
        connection_id: ConnectionId,
        notification: ServerNotification,
    ) {
        self.send_component_notification_to_connections(&[connection_id], &notification, true)
            .await;
    }
}
