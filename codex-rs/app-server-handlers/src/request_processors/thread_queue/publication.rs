use super::QueueGate;
use super::ThreadQueueRequestProcessor;
use crate::request_processors::Arc;
use crate::request_processors::Duration;
use crate::request_processors::HashMap;
use crate::request_processors::OutgoingMessageSender;
use crate::request_processors::ServerNotification;
use crate::request_processors::ThreadId;
use crate::request_processors::ThreadStateManager;
use codex_app_server_protocol_types::ThreadQueueChangedNotification;

impl ThreadQueueRequestProcessor {
    // SQLite is the committed source of truth both after a successful write
    // and if the writer exits before it can publish. The first observation
    // deliberately publishes the current revision; a concurrent edit between
    // subscribing and reading the baseline is never silently skipped.
    pub(crate) fn start_shared_revision_observer(&self) {
        let Some(db) = self.state_db.clone() else {
            return;
        };
        let processor = self.clone();
        self.background_tasks.spawn(async move {
            let mut timer = tokio::time::interval(Duration::from_secs(1));
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut gates = HashMap::new();
            loop {
                tokio::select! {
                    biased;
                    _ = processor.kick_shutdown.cancelled() => return,
                    _ = timer.tick() => {}
                }
                let subscribed = processor.thread_state_manager.subscribed_thread_ids().await;
                gates.retain(|id, _| subscribed.contains(id));
                for id in subscribed {
                    gates.entry(id).or_insert_with(|| processor.publication(id));
                }
                if gates.is_empty() {
                    continue;
                }
                let ids: Vec<_> = gates.keys().copied().collect();
                let poll = async {
                    let revisions = match db.read_thread_queue_revisions(&ids).await {
                        Ok(revisions) => revisions,
                        Err(error) => {
                            tracing::debug!(target: super::QUEUE_LOG_TARGET, %error, "failed to observe shared thread queue revisions");
                            return;
                        }
                    };
                    for (id, revision) in revisions {
                        if let Some(gate) = gates.get(&id) {
                            // Local mutations may commit before their response is queued.
                            // Do not publish ahead of the local admission owner.
                            let Ok(_admission) = gate.admission.try_acquire() else {
                                continue;
                            };
                            processor.changed(id, revision, Arc::clone(gate)).await;
                        }
                    }
                };
                tokio::select! {
                    biased;
                    _ = processor.kick_shutdown.cancelled() => return,
                    _ = poll => {}
                }
            }
        });
    }

    pub(super) async fn changed(&self, id: ThreadId, revision: u64, publication: Arc<QueueGate>) {
        publish_queue_change(
            &self.thread_state_manager,
            &self.outgoing,
            id,
            revision,
            publication,
        )
        .await;
    }

    // Capabilities are local, not durable queue mutations. Invalidate even
    // at the same revision when an origin unsubscribes or disconnects.
    pub(super) fn origins_changed(&self, ids: Vec<ThreadId>) {
        if ids.is_empty() {
            return;
        }
        let processor = self.clone();
        self.background_tasks.spawn(async move {
            for id in ids {
                notify_subscribers(&processor.thread_state_manager, &processor.outgoing, id, None).await;
            }
        });
    }
}

#[expect(
    clippy::await_holding_invalid_type,
    reason = "Serialize queue-change publication so revisions are delivered in increasing order"
)]
async fn publish_queue_change(
    thread_state_manager: &ThreadStateManager,
    outgoing: &OutgoingMessageSender,
    id: ThreadId,
    revision: u64,
    publication: Arc<QueueGate>,
) {
    let mut published_revision = publication.revision.lock().await;
    if revision <= *published_revision {
        return;
    }
    notify_subscribers(thread_state_manager, outgoing, id, Some(revision)).await;
    *published_revision = revision;
}

async fn notify_subscribers(
    thread_state_manager: &ThreadStateManager,
    outgoing: &OutgoingMessageSender,
    id: ThreadId,
    revision: Option<u64>,
) {
    let connections = thread_state_manager.subscribed_connection_ids(id).await;
    // Recovery publication outlives its RPC and may run after the last
    // subscriber disconnects. An empty target list means broadcast to outgoing.
    if !connections.is_empty() {
        outgoing
            .send_server_notification_to_connections(
                &connections,
                ServerNotification::ThreadQueueChanged(ThreadQueueChangedNotification {
                    thread_id: id.to_string(),
                    revision,
                }),
            )
            .await;
    }
}
