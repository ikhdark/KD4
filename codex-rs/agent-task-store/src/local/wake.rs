//! Read, wait for, and rebuild root wake streams from durable observations.

mod automatic;
pub(super) mod poller;
pub(super) mod subscriptions;

use super::*;
use crate::WakeEvent;
use crate::WakeRead;
use crate::WakeReadStatus;

impl LocalAgentTaskStore {
    async fn wait_for_wake_events_impl(
        &self,
        root_session_id: String,
        after_event_id: Option<WakeEventId>,
    ) -> StoreResult<WakeRead> {
        let waiter = self.durable_wake_poller.register(&root_session_id, false);
        let mut wake_rx = waiter.wake_rx.clone();
        let mut shutdown_rx = self.durable_wake_poller.shutdown.subscribe();
        loop {
            if *shutdown_rx.borrow() {
                return Err(sqlx::Error::PoolClosed.into());
            }
            let current = self
                .read_wake_events_impl(root_session_id.clone(), after_event_id)
                .await?;
            if !current.updated_agents.is_empty() {
                return Ok(current);
            }
            tokio::select! {
                changed = wake_rx.changed() => {
                    changed.map_err(|_| StoreError::from(sqlx::Error::PoolClosed))?;
                }
                _ = shutdown_rx.changed() => return Err(sqlx::Error::PoolClosed.into()),
            }
        }
    }

    async fn read_wake_events_impl(
        &self,
        root_session_id: String,
        after_event_id: Option<WakeEventId>,
    ) -> StoreResult<WakeRead> {
        if root_session_id.trim().is_empty() {
            return Err(StoreError::InvalidAssignment(
                "root session id cannot be empty".to_string(),
            ));
        }
        let mut transaction = self.pool.begin().await?;
        let Some(stream) = sqlx::query("SELECT next_sequence, retained_from_sequence, latest_event_id FROM wake_streams WHERE root_session_id = ?")
            .bind(&root_session_id)
            .fetch_optional(&mut *transaction)
            .await?
        else {
            if let Some(event_id) = after_event_id {
                return Err(StoreError::InvalidWakeWatermark(event_id.to_string()));
            }
            return Ok(WakeRead {
                status: WakeReadStatus::NoStream,
                reason: None,
                updated_agents: Vec::new(),
                latest_event_id: None,
                lost_to_retention_count: 0,
                remaining_count: 0,
                truncated_count: 0,
                timed_out: false,
            });
        };
        let retained_from = stream.get::<i64, _>("retained_from_sequence");
        let latest_sequence = stream.get::<i64, _>("next_sequence") - 1;
        let after_sequence = if let Some(event_id) = after_event_id {
            let owner_and_sequence = sqlx::query(
                "SELECT root_session_id, wake_sequence FROM observations WHERE wake_event_id = ?",
            )
            .bind(event_id.to_string())
            .fetch_optional(&mut *transaction)
            .await?;
            let Some(row) = owner_and_sequence else {
                return Err(StoreError::InvalidWakeWatermark(event_id.to_string()));
            };
            if row.get::<String, _>("root_session_id") != root_session_id {
                return Err(StoreError::InvalidWakeWatermark(event_id.to_string()));
            }
            row.get::<i64, _>("wake_sequence")
        } else {
            0
        };
        let start_sequence = (after_sequence + 1).max(retained_from);
        // Cursors and payloads come from the same append-only authority. A
        // damaged derived cache must never manufacture an unusable watermark.
        let rows = sqlx::query("SELECT body_json, assignment_id, attempt_id, wake_event_id FROM observations WHERE root_session_id = ? AND wake_sequence >= ? ORDER BY wake_sequence LIMIT ?")
            .bind(&root_session_id)
            .bind(start_sequence)
            .bind(MAX_WAKE_EVENTS_PER_READ as i64)
            .fetch_all(&mut *transaction)
            .await?;
        let updated_agents = rows
            .into_iter()
            .map(|row| wake_event_from_observation_row(&row))
            .collect::<StoreResult<Vec<WakeEvent>>>()?;
        let lost_to_retention = (retained_from - after_sequence - 1).max(0) as u64;
        let available = (latest_sequence - start_sequence + 1).max(0) as u64;
        let not_returned = available.saturating_sub(updated_agents.len() as u64);
        let reason = updated_agents.last().map(|event| event.reason);
        let latest_event_id = updated_agents
            .last()
            .map(|event| event.event_id)
            .or(after_event_id);
        transaction.commit().await?;
        Ok(WakeRead {
            status: if updated_agents.is_empty() {
                WakeReadStatus::Empty
            } else {
                WakeReadStatus::EventsAvailable
            },
            reason,
            timed_out: false,
            updated_agents,
            latest_event_id,
            lost_to_retention_count: lost_to_retention,
            remaining_count: not_returned,
            truncated_count: lost_to_retention + not_returned,
        })
    }

    pub(super) async fn rebuild_wake_streams_if_needed(&self) -> StoreResult<()> {
        if self.wake_streams_are_current().await? {
            return Ok(());
        }
        self.rebuild_wake_streams().await
    }

    async fn wake_streams_are_current(&self) -> StoreResult<bool> {
        let mismatch = sqlx::query_scalar::<_, i64>(
            r#"
            WITH RECURSIVE observation_roots(root_id) AS (
                SELECT (SELECT root_session_id FROM observations ORDER BY root_session_id LIMIT 1)
                UNION ALL
                SELECT (SELECT root_session_id FROM observations
                        WHERE root_session_id > observation_roots.root_id
                        ORDER BY root_session_id LIMIT 1)
                FROM observation_roots WHERE root_id IS NOT NULL
            ), tails AS (
                SELECT root_id,
                    (SELECT latest.wake_sequence FROM observations AS latest
                     WHERE latest.root_session_id = root_id
                     ORDER BY latest.wake_sequence DESC LIMIT 1) AS last_sequence,
                    (SELECT latest.wake_event_id FROM observations AS latest
                     WHERE latest.root_session_id = root_id
                     ORDER BY latest.wake_sequence DESC LIMIT 1) AS latest_event_id
                FROM observation_roots WHERE root_id IS NOT NULL
            )
            SELECT EXISTS (
                SELECT 1 FROM tails
                LEFT JOIN wake_streams ON wake_streams.root_session_id = tails.root_id
                WHERE wake_streams.root_session_id IS NULL
                    OR wake_streams.next_sequence != tails.last_sequence + 1
                    OR wake_streams.retained_from_sequence != MAX(tails.last_sequence - ? + 1, 1)
                    OR wake_streams.latest_event_id IS NOT tails.latest_event_id
                UNION ALL
                SELECT 1 FROM wake_streams
                WHERE NOT EXISTS (SELECT 1 FROM observations
                                  WHERE observations.root_session_id = wake_streams.root_session_id)
            )
            "#,
        )
        .bind(MAX_WAKE_EVENTS_PER_ROOT as i64)
        .fetch_one(&self.pool)
        .await?;
        // Payload integrity is checked against observations by each root's
        // bounded read; there is no second payload cache to authenticate.
        Ok(mismatch == 0)
    }

    async fn rebuild_wake_streams(&self) -> StoreResult<()> {
        let mut transaction = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        sqlx::query("DELETE FROM wake_streams")
            .execute(&mut *transaction)
            .await?;
        sqlx::query(
            "INSERT INTO wake_streams (root_session_id, next_sequence, retained_from_sequence, latest_event_id)
             SELECT observations.root_session_id, MAX(wake_sequence) + 1,
                 MAX(MAX(wake_sequence) - ? + 1, 1),
                 (SELECT latest.wake_event_id FROM observations AS latest
                  WHERE latest.root_session_id = observations.root_session_id
                  ORDER BY latest.wake_sequence DESC LIMIT 1)
             FROM observations GROUP BY observations.root_session_id",
        )
        .bind(MAX_WAKE_EVENTS_PER_ROOT as i64)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(())
    }

    pub fn read_wake_events(
        &self,
        root_session_id: String,
        after_event_id: Option<WakeEventId>,
    ) -> TaskStoreFuture<'_, WakeRead> {
        Box::pin(async move {
            self.read_wake_events_impl(root_session_id, after_event_id)
                .await
        })
    }

    /// Capture the authoritative stream tail without replaying old progress.
    /// Call before inspecting selected state; the existing wait then closes the
    /// read/subscribe race. Do not use the derived stream cache as evidence.
    pub async fn current_wake_cursor(&self, root_session_id: &str) -> StoreResult<Option<WakeEventId>> {
        let cursor = sqlx::query_scalar::<_, String>(
            "SELECT wake_event_id FROM observations WHERE root_session_id = ? ORDER BY wake_sequence DESC LIMIT 1",
        ).bind(root_session_id).fetch_optional(&self.pool).await?;
        cursor
            .as_deref()
            .map(|value| parse_persisted_id(value, "observations.wake_event_id"))
            .transpose()
    }

    pub fn wait_for_wake_events(
        &self,
        root_session_id: String,
        after_event_id: Option<WakeEventId>,
    ) -> TaskStoreFuture<'_, WakeRead> {
        Box::pin(async move {
            self.wait_for_wake_events_impl(root_session_id, after_event_id)
                .await
        })
    }
}

fn wake_event_from_observation_row(row: &sqlx::sqlite::SqliteRow) -> StoreResult<WakeEvent> {
    let observation: RuntimeObservation = decode(&row.get::<String, _>("body_json"))?;
    if observation.assignment_id.to_string() != row.get::<String, _>("assignment_id")
        || observation.attempt_id.to_string() != row.get::<String, _>("attempt_id")
        || observation.wake_event_id.to_string() != row.get::<String, _>("wake_event_id")
    {
        return Err(StoreError::CorruptData("authoritative wake observation identity mismatch".into()));
    }
    Ok(WakeEvent { event_id: observation.wake_event_id, assignment_id: observation.assignment_id,
        attempt_id: observation.attempt_id, reason: observation.kind,
        summary: observation.summary, created_at: observation.created_at })
}
