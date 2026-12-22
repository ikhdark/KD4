use super::ConnectionId;
use super::DeliveryRoute;
use super::NotificationEnqueue;
use super::OutgoingEnvelope;
use super::OutgoingMessage;
use super::OutgoingMessageSender;
use super::OutgoingWriteReceipt;
use super::RESOURCE_DELIVERY_TIMEOUT;
use super::RoutePublicationFence;
use super::ServerNotificationPermit;
use super::TerminalBroadcastOutcome;
use super::ThreadScopedOutgoingMessageSender;
use super::clone_or_take_last;
use std::collections::HashSet;
use std::sync::atomic::Ordering;

use codex_app_server_protocol_types::ServerNotification;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::warn;

#[derive(Clone, Copy, PartialEq, Eq)]
enum BroadcastFailure {
    Shutdown,
    Deadline,
    LaneClosed,
}

impl BroadcastFailure {
    fn as_str(self) -> &'static str {
        match self {
            Self::Shutdown => "delivery shutdown",
            Self::Deadline => "notification admission timed out",
            Self::LaneClosed => "notification lane closed",
        }
    }
}

/// Settled whole-file bodies carried by a completed file change, when present.
fn completed_file_change_effects(
    notification: &mut ServerNotification,
) -> Option<&mut Option<codex_protocol::items::FileChangeEffects>> {
    match notification {
        ServerNotification::ItemCompleted(completed) => match &mut completed.item {
            codex_app_server_protocol_types::ThreadItem::FileChange { effects, .. }
                if effects.is_some() =>
            {
                Some(effects)
            }
            _ => None,
        },
        _ => None,
    }
}

impl ThreadScopedOutgoingMessageSender {
    pub async fn send_server_notification(&self, notification: ServerNotification) {
        self.outgoing
            .analytics_events_client
            .track_notification(&notification);
        if self.connection_ids.is_empty() {
            return;
        }
        self.outgoing
            .send_thread_notification(self.connection_ids.as_slice(), notification)
            .await;
    }

    pub async fn send_experimental_notification_to_subscriber(
        &self,
        connection_id: ConnectionId,
        notification: ServerNotification,
    ) {
        if self.experimental_api_connection_ids.contains(&connection_id) {
            self.outgoing
                .send_thread_notification(&[connection_id], notification)
                .await;
        }
    }
}

impl OutgoingMessageSender {
    /// Delivers a thread notification, keeping settled file bodies for the
    /// connections that requested them. Every completed file change otherwise
    /// repeats whole files to clients that only render the diff.
    pub(super) async fn send_thread_notification(
        &self,
        connection_ids: &[ConnectionId],
        mut notification: ServerNotification,
    ) {
        if completed_file_change_effects(&mut notification).is_none() {
            self.send_server_notification_to_connections(connection_ids, notification)
                .await;
            return;
        }

        let (requested, remaining) = {
            let active = self.active_connections.lock().await;
            let mut requested = Vec::new();
            let mut remaining = Vec::new();
            for &id in connection_ids {
                if let Some(connection) = active.get(&id)
                    && !connection.delivery_failure.is_cancelled()
                {
                    if connection.file_change_effects {
                        requested.push(id);
                    } else {
                        remaining.push(id);
                    }
                }
            }
            (requested, remaining)
        };

        // An empty target list means broadcast; never widen delivery here.
        if !requested.is_empty() {
            if remaining.is_empty() {
                self.send_server_notification_to_connections(&requested, notification)
                    .await;
                return;
            }
            self.send_server_notification_to_connections(&requested, notification.clone())
                .await;
        }
        if !remaining.is_empty() {
            if let Some(effects) = completed_file_change_effects(&mut notification) {
                *effects = None;
            }
            self.send_server_notification_to_connections(&remaining, notification)
                .await;
        }
    }

    async fn broadcast_failure_targets(&self) -> Vec<(ConnectionId, DeliveryRoute)> {
        self.active_connections.lock().await.iter()
            .filter(|(_, route)| {
                route.initialized.load(Ordering::Acquire) && !route.delivery_failure.is_cancelled()
            })
            .map(|(connection_id, route)| (*connection_id, route.delivery_route()))
            .collect()
    }

    async fn fail_captured_broadcast(&self, targets: Vec<(ConnectionId, DeliveryRoute)>) {
        let active = self.active_connections.lock().await;
        for (connection_id, route) in targets {
            if route.is_current(active.get(&connection_id)) {
                route.fail();
            }
        }
    }

    pub async fn send_server_notification(&self, notification: ServerNotification) {
        self.send_server_notification_to_connections(&[], notification)
            .await;
    }

    pub async fn reserve_server_notification(&self) -> Option<ServerNotificationPermit> {
        let deadline = tokio::time::Instant::now() + RESOURCE_DELIVERY_TIMEOUT;
        let targets = self.broadcast_failure_targets().await;
        let permit = tokio::select! {
            biased;
            _ = self.delivery_shutdown.cancelled() => return None,
            result = tokio::time::timeout_at(deadline, self.notification_sender().clone().reserve_owned()) => {
                result.ok().and_then(std::result::Result::ok)
            }
        };
        match permit {
            Some(permit) if tokio::time::Instant::now() < deadline => {
                return Some(ServerNotificationPermit {
                    permit,
                    deadline,
                    targets,
                    shutdown: self.delivery_shutdown.clone(),
                });
            }
            permit => drop(permit),
        }
        warn!(target: "codex_app_server_rpc::outgoing_message", "server notification reservation failed or exceeded its budget");
        self.fail_captured_broadcast(targets).await;
        None
    }

    pub fn try_send_server_notification(&self, notification: ServerNotification) -> bool {
        tracing::trace!(target: "codex_app_server_rpc::outgoing_message", "app-server event: {notification}");
        if let Err(err) = self
            .notification_sender()
            .try_send(OutgoingEnvelope::Broadcast {
                message: OutgoingMessage::AppServerNotification(notification),
            })
        {
            warn!(target: "codex_app_server_rpc::outgoing_message", "failed to enqueue server notification to client: {err:?}");
            return false;
        }
        true
    }

    /// Reserve notification capacity while a resource owner independently drains
    /// its pipes. Keep this future in that owner's select loop, never await it
    /// instead of draining; unadmitted bytes belong in the terminal suffix.
    pub async fn reserve_server_notification_capacity<'a>(
        &'a self,
        cancellation: &CancellationToken,
    ) -> Option<mpsc::Permit<'a, OutgoingEnvelope>> {
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => None,
            _ = self.delivery_shutdown.cancelled() => None,
            permit = self.notification_sender().reserve() => permit.ok(),
        }
    }

    /// Settle terminal broadcast admission within a caller's existing deadline.
    /// The caller can hold generation custody until this returns. A failed
    /// admission only retires routes captured before the send. The returned
    /// outcome distinguishes an expired attempt with no route snapshot.
    pub async fn send_terminal_broadcast_until(
        &self,
        notification: ServerNotification,
        deadline: tokio::time::Instant,
    ) -> TerminalBroadcastOutcome {
        tracing::trace!(target: "codex_app_server_rpc::outgoing_message", targeted_connections = 0, "app-server event: {notification}");
        let observation = notification_route_observation(&[], &notification);
        let mut failure_targets = None;
        let failure = tokio::select! {
            biased;
            _ = self.delivery_shutdown.cancelled() => Some(BroadcastFailure::Shutdown),
            _ = tokio::time::sleep_until(deadline) => Some(BroadcastFailure::Deadline),
            failure = async {
                failure_targets = Some(self.broadcast_failure_targets().await);
                let Ok(permit) = self.notification_sender().reserve().await else {
                    return Some(BroadcastFailure::LaneClosed);
                };
                if self.delivery_shutdown.is_cancelled() {
                    return Some(BroadcastFailure::Shutdown);
                }
                if tokio::time::Instant::now() >= deadline {
                    return Some(BroadcastFailure::Deadline);
                }
                permit.send(OutgoingEnvelope::Broadcast {
                    message: OutgoingMessage::AppServerNotification(notification),
                });
                None
            } => failure,
        };
        let outcome = if let Some(reason) = failure {
            let route_snapshot_available = failure_targets.is_some();
            warn!(target: "codex_app_server_rpc::outgoing_message", reason = reason.as_str(), route_snapshot_available, "failed to enqueue terminal broadcast");
            if reason == BroadcastFailure::Shutdown {
                TerminalBroadcastOutcome::Shutdown
            } else if let Some(targets) = failure_targets {
                // Do not acquire another lock after the caller's deadline.
                for (_, route) in targets {
                    route.fail();
                }
                TerminalBroadcastOutcome::FailedWithRouteSnapshot
            } else {
                TerminalBroadcastOutcome::FailedBeforeRouteSnapshot
            }
        } else {
            TerminalBroadcastOutcome::Enqueued
        };
        finish_notification_route(observation, NotificationRoute::Broadcast { enqueued: failure.is_none() });
        outcome
    }

    // Keep the timed fanout state out of callers that dispatch many notification variants.
    // Only allocation is eager; tracing, deadlines, locks and delivery still begin on poll.
    pub fn send_server_notification_to_connections<'a>(
        &'a self,
        connection_ids: &'a [ConnectionId],
        notification: ServerNotification,
    ) -> std::pin::Pin<Box<impl std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            tracing::trace!(target: "codex_app_server_rpc::outgoing_message",
                targeted_connections = connection_ids.len(),
                "app-server event: {notification}"
            );
            let observation = notification_route_observation(connection_ids, &notification);
            let outgoing_message = OutgoingMessage::AppServerNotification(notification);
            let delivery_deadline = tokio::time::Instant::now() + RESOURCE_DELIVERY_TIMEOUT;
            if connection_ids.is_empty() {
                let targets = self.broadcast_failure_targets().await;
                let permit = tokio::select! {
                    biased;
                    _ = self.delivery_shutdown.cancelled() => None,
                    result = tokio::time::timeout_at(delivery_deadline, self.notification_sender().reserve()) => {
                        result.ok().and_then(std::result::Result::ok)
                    }
                };
                let sent = if let Some(permit) = permit
                    && !self.delivery_shutdown.is_cancelled()
                    && tokio::time::Instant::now() < delivery_deadline
                {
                    permit.send(OutgoingEnvelope::Broadcast { message: outgoing_message });
                    true
                } else {
                    false
                };
                if !sent && !self.delivery_shutdown.is_cancelled() {
                    warn!(target: "codex_app_server_rpc::outgoing_message", "server notification delivery failed or exceeded its budget");
                    self.fail_captured_broadcast(targets).await;
                }
                finish_notification_route(observation, NotificationRoute::Broadcast { enqueued: sent });
                return;
            }
            let mut seen = HashSet::new();
            let targets = {
                let active = self.active_connections.lock().await;
                connection_ids.iter().filter_map(|&id| {
                    if !seen.insert(id) {
                        return None;
                    }
                    let route = active.get(&id)?;
                    (!route.delivery_failure.is_cancelled()).then(|| (id, route.delivery_route()))
                }).collect::<Vec<_>>()
            };
            let target_count = targets.len();
            let mut outgoing_message = Some(outgoing_message);
            let mut delivered = 0;
            for (index, (connection_id, route)) in targets.into_iter().enumerate() {
                let outcome = self.enqueue_targeted_notification(
                    connection_id, &route, delivery_deadline, None, None,
                    || clone_or_take_last(&mut outgoing_message, index + 1 == target_count),
                ).await;
                if outcome == NotificationEnqueue::Enqueued {
                    delivered += 1;
                }
            }
            finish_notification_route(observation, NotificationRoute::Targeted { delivered, expected: seen.len() });
        })
    }

    /// Enqueues one resource-owned notification without allowing transport
    /// backpressure to own the resource's lifetime.
    pub async fn send_server_notification_to_connection_bounded(
        &self,
        connection_id: ConnectionId,
        notification: ServerNotification,
        cancellation: &CancellationToken,
    ) -> bool {
        self.enqueue_server_notification_bounded(connection_id, notification, cancellation, None)
            .await
    }

    /// A later fence on this same notification lane also covers earlier
    /// admissions, including notifications intentionally filtered by the route.
    pub async fn send_server_notification_with_publication_fence(
        &self,
        connection_id: ConnectionId,
        notification: ServerNotification,
        cancellation: &CancellationToken,
    ) -> Option<RoutePublicationFence> {
        let (receipt, fence) = self.publication_fence(/*allow_filtering*/ true);
        self.enqueue_server_notification_bounded(connection_id, notification, cancellation, receipt)
            .await
            .then_some(fence)
    }

    async fn enqueue_server_notification_bounded(
        &self,
        connection_id: ConnectionId,
        notification: ServerNotification,
        cancellation: &CancellationToken,
        receipt: Option<OutgoingWriteReceipt>,
    ) -> bool {
        tracing::trace!(target: "codex_app_server_rpc::outgoing_message", ?connection_id, "app-server bounded event: {notification}");
        let deadline = tokio::time::Instant::now() + RESOURCE_DELIVERY_TIMEOUT;
        let Some(route) = self.delivery_route(connection_id).await else {
            return false;
        };
        self.enqueue_targeted_notification(
            connection_id, &route, deadline, Some(cancellation), receipt,
            || Some(OutgoingMessage::AppServerNotification(notification)),
        ).await == NotificationEnqueue::Enqueued
    }

    pub(super) async fn enqueue_targeted_notification(
        &self,
        connection_id: ConnectionId,
        route: &DeliveryRoute,
        deadline: tokio::time::Instant,
        cancellation: Option<&CancellationToken>,
        receipt: Option<OutgoingWriteReceipt>,
        make_message: impl FnOnce() -> Option<OutgoingMessage>,
    ) -> NotificationEnqueue {
        let cancellation_outcome = |route_current: bool| {
            if !route_current {
                Some(NotificationEnqueue::RouteClosed)
            } else if cancellation.is_some_and(CancellationToken::is_cancelled) {
                Some(NotificationEnqueue::Cancelled)
            } else if self.delivery_shutdown.is_cancelled() {
                Some(NotificationEnqueue::Shutdown)
            } else {
                None
            }
        };
        let publish = async {
            let Ok(permit) = self.notification_sender().reserve().await else {
                return NotificationEnqueue::LaneClosed;
            };
            if let Some(outcome) = cancellation_outcome(!route.failed.is_cancelled()) {
                return outcome;
            }
            if tokio::time::Instant::now() >= deadline {
                return NotificationEnqueue::Deadline;
            }
            let Some(message) = make_message() else {
                return NotificationEnqueue::LaneClosed;
            };

            // Revalidate the captured route after projection without keeping a
            // reserved slot indefinitely while the active-route fence is busy.
            let active = self.active_connections.lock().await;
            if let Some(outcome) = cancellation_outcome(route.is_current(active.get(&connection_id))) {
                return outcome;
            }
            if tokio::time::Instant::now() >= deadline {
                return NotificationEnqueue::Deadline;
            }
            permit.send(OutgoingEnvelope::ToConnection {
                connection_id,
                message,
                write_complete_tx: receipt,
            });
            NotificationEnqueue::Enqueued
        };
        let delivery = async {
            let outcome = tokio::time::timeout_at(deadline, publish)
                .await
                .unwrap_or(NotificationEnqueue::Deadline);
            if matches!(outcome, NotificationEnqueue::LaneClosed | NotificationEnqueue::Deadline) {
                // The capacity permit is already released. Cancellation still
                // outranks retiring the exact route for failed admission.
                let active = self.active_connections.lock().await;
                if let Some(outcome) = cancellation_outcome(route.is_current(active.get(&connection_id))) {
                    return outcome;
                }
                warn!(target: "codex_app_server_rpc::outgoing_message", ?connection_id, ?outcome, "failed to enqueue targeted notification");
                route.fail();
            }
            outcome
        };
        tokio::select! {
            biased;
            _ = route.failed.cancelled() => NotificationEnqueue::RouteClosed,
            _ = async {
                match cancellation {
                    Some(token) => token.cancelled().await,
                    None => std::future::pending().await,
                }
            } => NotificationEnqueue::Cancelled,
            _ = self.delivery_shutdown.cancelled() => NotificationEnqueue::Shutdown,
            outcome = delivery => outcome,
        }
    }
}

enum NotificationRoute {
    Broadcast { enqueued: bool },
    Targeted { delivered: usize, expected: usize },
}

fn finish_notification_route(
    observation: Option<codex_protocol::timing::observations::Span>,
    route: NotificationRoute,
) {
    if let Some(observation) = observation {
        let (enqueued, facts) = match route {
            NotificationRoute::Broadcast { enqueued } => (enqueued, serde_json::json!({"broadcast":true})),
            NotificationRoute::Targeted { delivered, expected } => (
                delivered == expected,
                serde_json::json!({"enqueued":delivered, "expected":expected}),
            ),
        };
        observation.finish(if enqueued { "enqueued" } else { "delivery_failed" }, facts);
    }
}

fn notification_route_observation(
    connection_ids: &[ConnectionId],
    notification: &ServerNotification,
) -> Option<codex_protocol::timing::observations::Span> {
    codex_protocol::timing::observations::enabled().then(|| {
        let (thread, turn, output, source) = match notification {
            ServerNotification::AgentMessageDelta(delta) => (
                delta.thread_id.as_str(),
                delta.turn_id.as_str(),
                delta.item_id.as_str(),
                delta.source_occurrence.as_deref(),
            ),
            _ => ("", "", "", None),
        };
        codex_protocol::timing::observations::Span::start(
            "notification_route",
            thread,
            turn,
            output,
            serde_json::json!({
                "target_connections":connection_ids.iter().map(|id| id.0).collect::<Vec<_>>(),
                "broadcast":connection_ids.is_empty(),
                "source_occurrence":source,
            }),
        )
    })
}
