//! Live prerequisite authority, using the store's existing root revision owner.
mod acceptance;

use super::*;
use serde::Deserialize;
pub use acceptance::AcceptanceObservation;
pub use acceptance::AcceptanceReadiness;
pub use acceptance::AcceptanceSubscription;
pub use acceptance::AcceptanceTarget;

/// One root-state registration per subscription, released with the waiter.
/// Register before observing authority, including for cross-process commits.
struct ReadinessWake {
    store: LocalAgentTaskStore,
    waiter: DurableWakeWaiter,
    shutdown: watch::Receiver<bool>,
    observes_live_source: bool,
}

impl ReadinessWake {
    fn register(store: &LocalAgentTaskStore, root: &str) -> Self {
        Self {
            store: store.clone(),
            waiter: store.durable_wake_poller.register(root, true),
            shutdown: store.durable_wake_poller.shutdown.subscribe(),
            observes_live_source: false,
        }
    }

    async fn begin_observation(&mut self) -> StoreResult<sqlx::Transaction<'static, sqlx::Sqlite>> {
        // Acknowledge BEFORE opening the snapshot: never swallow a later commit.
        self.waiter.wake_rx.borrow_and_update();
        if *self.shutdown.borrow() {
            return Err(sqlx::Error::PoolClosed.into());
        }
        self.observes_live_source = false;
        Ok(self.store.pool.begin().await?)
    }

    async fn wait_for_change(&mut self) -> StoreResult<()> {
        tokio::select! {
            changed = self.waiter.wake_rx.changed() => {
                changed.map_err(|_| StoreError::from(sqlx::Error::PoolClosed))
            }
            _ = self.shutdown.changed() => Err(sqlx::Error::PoolClosed.into()),
            // Filesystem-only drift and restoration do not commit a task revision.
            _ = tokio::time::sleep(EXTERNAL_WAKE_RECHECK_INTERVAL), if self.observes_live_source => Ok(()),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DependencyReadiness {
    pub assignment_id: AssignmentId,
    pub attempt_id: AttemptId,
    /// Observation revision, not permission to reuse acceptance after a mutation.
    pub revision: i64,
    /// Semantic identity: unrelated root updates do not redeliver readiness.
    pub cursor: String,
    pub ready: bool,
    pub blockers: Vec<DependencyBlocker>,
}

/// Dropping the subscription releases its poller interest; no detached worker.
pub struct DependencySubscription {
    wake: ReadinessWake,
    assignment_id: AssignmentId,
    attempt_id: AttemptId,
}

impl LocalAgentTaskStore {
    pub async fn subscribe_dependency_readiness(
        &self,
        assignment_id: AssignmentId,
        attempt_id: AttemptId,
    ) -> StoreResult<DependencySubscription> {
        let mut transaction = self.pool.begin().await?;
        let assignment = load_assignment_tx(&mut transaction, assignment_id).await?;
        transaction.rollback().await?;
        Ok(DependencySubscription {
            wake: ReadinessWake::register(self, &assignment.root_session_id),
            assignment_id,
            attempt_id,
        })
    }
}

impl DependencySubscription {
    pub async fn observe(&mut self) -> StoreResult<DependencyReadiness> {
        let mut transaction = self.wake.begin_observation().await?;
        let assignment = load_assignment_tx(&mut transaction, self.assignment_id).await?;
        let attempt = load_current_attempt_tx(&mut transaction, self.assignment_id).await?;
        if attempt.attempt_id != self.attempt_id || attempt.state != AttemptState::Active {
            return Err(StoreError::AttemptNotActive(self.attempt_id));
        }
        let revision = sqlx::query_scalar::<_, i64>(
            "SELECT revision FROM root_task_state_revision WHERE root_session_id = ?",
        ).bind(&assignment.root_session_id).fetch_one(&mut *transaction).await?;
        let captured = load_dependency_admissions_tx(&mut transaction, self.assignment_id).await?;
        let blockers = observe_dependency_authority_tx(
            &mut transaction, &assignment, &captured, &mut self.wake.observes_live_source,
        ).await?;
        transaction.rollback().await?;
        let cursor = hash_bytes(serde_json::to_vec(&(self.assignment_id, self.attempt_id, &blockers))?.as_slice());
        Ok(DependencyReadiness {
            assignment_id: self.assignment_id, attempt_id: self.attempt_id,
            revision, cursor, ready: blockers.is_empty(), blockers,
        })
    }

    /// Initial observation, or the next semantic change after a delivered cursor.
    /// Cancellation is owned by the caller dropping this future/subscription.
    pub async fn next(&mut self, after_cursor: Option<&str>) -> StoreResult<DependencyReadiness> {
        loop {
            let state = self.observe().await?;
            if after_cursor != Some(state.cursor.as_str()) {
                return Ok(state);
            }
            tracing::trace!(target: "codex_storage_runtime", stage = "dependency_wait_parked",
                assignment_id = %self.assignment_id, observes_live_source = self.wake.observes_live_source);
            self.wake.wait_for_change().await?;
        }
    }
}
