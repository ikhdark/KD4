//! Refresh subscribed roots after local notifications and external SQLite commits.
use super::subscriptions::WakeSubscriptions;
use crate::local::*;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

pub(in crate::local) struct DurableWakePoller {
    subscriptions: Arc<WakeSubscriptions>,
    waiter_count: AtomicUsize,
    active: watch::Sender<bool>,
    pub(in crate::local) shutdown: watch::Sender<bool>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl DurableWakePoller {
    pub(in crate::local) fn spawn(
        mut connection: sqlx::pool::PoolConnection<sqlx::Sqlite>,
        wake_revision: Arc<watch::Sender<u64>>,
        watermark: i64,
    ) -> Arc<Self> {
        let (active, mut active_rx) = watch::channel(false);
        let (shutdown, mut shutdown_rx) = watch::channel(false);
        let subscriptions = Arc::new(WakeSubscriptions::default());
        let task_subscriptions = Arc::clone(&subscriptions);
        let mut local_wake = wake_revision.subscribe();
        let task = tokio::spawn(async move {
            let mut watermark = watermark;
            loop {
                while !*active_rx.borrow() {
                    tokio::select! {
                        changed = active_rx.changed() => {
                            if changed.is_err() {
                                return;
                            }
                        }
                        changed = shutdown_rx.changed() => {
                            if changed.is_err() || *shutdown_rx.borrow() {
                                return;
                            }
                        }
                    }
                }

                let locally_notified = tokio::select! {
                    changed = active_rx.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        true
                    }
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            return;
                        }
                        continue;
                    }
                    changed = local_wake.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        true
                    }
                    _ = tokio::time::sleep(EXTERNAL_WAKE_RECHECK_INTERVAL) => {
                        false
                    }
                };
                let refresh = match durable_wake_watermark(&mut connection).await {
                    Ok(next) => {
                        let changed = next != watermark;
                        watermark = next;
                        changed || locally_notified
                    }
                    Err(error) => {
                        tracing::warn!(target: LOCAL_TRACE_TARGET, %error, "durable wake poll failed");
                        task_subscriptions.notify_error();
                        continue;
                    }
                };
                if refresh && let Err(error) = task_subscriptions.refresh(&mut connection).await {
                    tracing::warn!(target: LOCAL_TRACE_TARGET, %error, "root wake refresh failed");
                    task_subscriptions.notify_error();
                }
            }
        });
        Arc::new(Self {
            subscriptions,
            waiter_count: AtomicUsize::new(0),
            active,
            shutdown,
            task: Mutex::new(Some(task)),
        })
    }

    pub(in crate::local) fn register(self: &Arc<Self>, root: &str, state: bool) -> DurableWakeWaiter {
        let wake_rx = self.subscriptions.register(root, state);
        if self.waiter_count.fetch_add(1, Ordering::AcqRel) == 0 {
            self.active.send_replace(true);
        }
        DurableWakeWaiter {
            poller: Arc::clone(self),
            root: root.into(),
            wake_rx,
        }
    }

    pub(in crate::local) async fn close(&self) {
        self.shutdown.send_replace(true);
        let task = self.task.lock().ok().and_then(|mut task| task.take());
        if let Some(task) = task {
            let _ = task.await;
        }
    }
}

pub(in crate::local) struct DurableWakeWaiter {
    poller: Arc<DurableWakePoller>,
    root: String,
    pub(in crate::local) wake_rx: watch::Receiver<u64>,
}

impl Drop for DurableWakeWaiter {
    fn drop(&mut self) {
        self.poller.subscriptions.unregister(&self.root);
        if self.poller.waiter_count.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.poller.active.send_if_modified(|active| {
                if self.poller.waiter_count.load(Ordering::Acquire) == 0 {
                    *active = false;
                    true
                } else {
                    false
                }
            });
        }
    }
}

pub(in crate::local) async fn durable_wake_watermark(connection: &mut sqlx::SqliteConnection) -> StoreResult<i64> {
    // SQLite increments data_version on this connection whenever another
    // connection commits. Unlike a MAX(rowid) watermark, it also observes
    // delete-and-reinsert sequences that reuse a rowid.
    Ok(sqlx::query_scalar::<_, i64>("PRAGMA data_version")
        .fetch_one(connection)
        .await?)
}
