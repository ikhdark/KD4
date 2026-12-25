//! Stage and commit automatic wake cursors together with delivery receipts.
use crate::local::*;
use chrono::Utc;
use crate::StoreResult;
use crate::WakeEventId;
use sqlx::Row;

fn validate_cursor_keys(root_session_id: &str, consuming_agent_path: &str) -> StoreResult<()> {
    if root_session_id.trim().is_empty() || consuming_agent_path.trim().is_empty() {
        return Err(StoreError::InvalidAssignment(
            "automatic wake cursor keys cannot be empty".to_string(),
        ));
    }
    Ok(())
}

// An existing cursor remains an exact CAS anchor even if its assignment
// retired. Only its current-version delivery can participate in recovery.
async fn load_automatic_cursor<'e>(
    executor: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
    root_session_id: &str,
    consuming_agent_path: &str,
) -> StoreResult<Option<(Option<WakeEventId>, Option<String>)>> {
    let Some(row) = wake_query!(
        "SELECT c.event_id, CASE WHEN o.current_record THEN c.delivery_json END AS delivery_json,
                o.wake_event_id IS NOT NULL AS observation_exists
         FROM automatic_wake_cursors c
         LEFT JOIN wakes o ON o.wake_event_id = c.event_id
             AND o.root_session_id = c.root_session_id
         WHERE c.root_session_id = ? AND c.consuming_agent_path = ?",
    )
    .bind(root_session_id)
    .bind(consuming_agent_path)
    .fetch_optional(executor)
    .await?
    else {
        return Ok(None);
    };
    let event_id = row.try_get::<Option<&str>, _>("event_id")?
        .map(|value| parse_persisted_id(value, "automatic_wake_cursors.event_id"))
        .transpose()?;
    if event_id.is_some() && !row.try_get::<bool, _>("observation_exists")? {
        return Err(missing_automatic_wake_observation());
    }
    Ok(Some((event_id, row.try_get("delivery_json")?)))
}

impl LocalAgentTaskStore {
    /// Prepare acquisition together with the preceding delivery receipt from
    /// the same cursor snapshot. A new cursor is not visible until commit.
    pub async fn prepare_automatic_wake_cursor(
        &self,
        root_session_id: String,
        consuming_agent_path: String,
    ) -> StoreResult<PreparedAutomaticWakeCursor<(Option<WakeEventId>, Option<String>)>> {
        validate_cursor_keys(&root_session_id, &consuming_agent_path)?;
        // Existing cursors are read-only observations. Do not wait for a
        // maintenance writer on the existing-cursor path.
        if let Some(value) = load_automatic_cursor(&self.pool, &root_session_id, &consuming_agent_path).await? {
            return Ok(PreparedAutomaticWakeCursor { transaction: None, value });
        }
        let mut transaction = self.pool.begin().await?;
        // Reserve the writer before sampling the initial watermark. Upgrading a
        // read snapshot after concurrent mailbox writes fails with SQLITE_BUSY_SNAPSHOT.
        sqlx::query("UPDATE automatic_wake_cursors SET updated_at = updated_at WHERE root_session_id = ? AND consuming_agent_path = ?")
            .bind(&root_session_id)
            .bind(&consuming_agent_path)
            .execute(&mut *transaction)
            .await?;
        if let Some(value) = load_automatic_cursor(&mut *transaction, &root_session_id, &consuming_agent_path).await? {
            return Ok(PreparedAutomaticWakeCursor { transaction: Some(transaction), value });
        }

        let snapshot_before = super::wake_cursor_before_tail(
            &mut *transaction, &root_session_id, MAX_WAKE_EVENTS_PER_READ,
        ).await?;
        sqlx::query(
            "INSERT OR IGNORE INTO automatic_wake_cursors
             (root_session_id, consuming_agent_path, event_id, updated_at)
             VALUES (?, ?, ?, ?)",
        )
        .bind(&root_session_id)
        .bind(&consuming_agent_path)
        .bind(&snapshot_before)
        .bind(encode(&Utc::now())?)
        .execute(&mut *transaction)
        .await?;
        let value = load_automatic_cursor(&mut *transaction, &root_session_id, &consuming_agent_path)
            .await?
            .ok_or(sqlx::Error::RowNotFound)?;
        Ok(PreparedAutomaticWakeCursor { transaction: Some(transaction), value })
    }

    /// Stage the cursor and its retained receipt atomically, but leave commit
    /// admission to the wait owner. Dropping a losing preparation is safe.
    pub async fn prepare_automatic_wake_delivery(
        &self,
        root_session_id: String,
        consuming_agent_path: String,
        expected: Option<WakeEventId>,
        next: WakeEventId,
        delivery_json: String,
    ) -> StoreResult<PreparedAutomaticWakeCursor<bool>> {
        async fn wake_event_sequence_tx(
            transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
            root_session_id: &str,
            event_id: WakeEventId,
        ) -> StoreResult<Option<(i64, bool)>> {
            wake_query!(
                "SELECT wake_sequence, current_record FROM wakes
                 WHERE wake_event_id = ? AND root_session_id = ?",
            )
            .bind(event_id.to_string())
            .bind(root_session_id)
            .fetch_optional(&mut **transaction)
            .await?
            .map(|row| Ok((row.try_get("wake_sequence")?, row.try_get("current_record")?)))
            .transpose()
        }

        validate_cursor_keys(&root_session_id, &consuming_agent_path)?;
        let mut transaction = self.pool.begin().await?;
        sqlx::query(
            "UPDATE automatic_wake_cursors SET updated_at = updated_at
             WHERE root_session_id = ? AND consuming_agent_path = ?",
        )
        .bind(&root_session_id)
        .bind(&consuming_agent_path)
        .execute(&mut *transaction)
        .await?;
        let Some(row) = sqlx::query(
            "SELECT event_id FROM automatic_wake_cursors
             WHERE root_session_id = ? AND consuming_agent_path = ?",
        )
        .bind(&root_session_id)
        .bind(&consuming_agent_path)
        .fetch_optional(&mut *transaction)
        .await?
        else {
            return Ok(PreparedAutomaticWakeCursor {
                transaction: Some(transaction),
                value: false,
            });
        };
        let stored = row.try_get::<Option<String>, _>("event_id")?;
        let next_is_current = expected == Some(next);
        let expected = expected.map(|value| value.to_string());
        if stored != expected {
            return Ok(PreparedAutomaticWakeCursor {
                transaction: Some(transaction),
                value: false,
            });
        }
        let (next_sequence, visible) = wake_event_sequence_tx(&mut transaction, &root_session_id, next)
            .await?
            .ok_or_else(|| {
                // The matching stored cursor also names this observation.
                if next_is_current {
                    missing_automatic_wake_observation()
                } else {
                    StoreError::InvalidWakeWatermark(next.to_string())
                }
            })?;
        if !visible {
            return Err(StoreError::InvalidWakeWatermark(next.to_string()));
        }
        if let Some(stored) = stored {
            let current = parse_persisted_id(&stored, "automatic_wake_cursors.event_id")?;
            let (current_sequence, _) =
                wake_event_sequence_tx(&mut transaction, &root_session_id, current)
                    .await?
                    .ok_or_else(missing_automatic_wake_observation)?;
            if next_sequence < current_sequence {
                return Err(StoreError::WakeWatermarkRegression {
                    current: current_sequence,
                    next: next_sequence,
                });
            }
        }
        let changed = sqlx::query(
            "UPDATE automatic_wake_cursors
             SET event_id = ?, updated_at = ?, delivery_json = ?
             WHERE root_session_id = ? AND consuming_agent_path = ?",
        )
        .bind(next.to_string())
        .bind(encode(&Utc::now())?)
        .bind(delivery_json)
        .bind(&root_session_id)
        .bind(&consuming_agent_path)
        .execute(&mut *transaction)
        .await?;
        Ok(PreparedAutomaticWakeCursor {
            transaction: Some(transaction),
            value: changed.rows_affected() == 1,
        })
    }

    pub fn automatic_wake_delivery(
        &self,
        root_session_id: String,
        consuming_agent_path: String,
    ) -> TaskStoreFuture<'_, Option<String>> {
        Box::pin(async move {
            Ok(load_automatic_cursor(&self.pool, &root_session_id, &consuming_agent_path)
                .await?
                .and_then(|(_, delivery)| delivery))
        })
    }
}

fn missing_automatic_wake_observation() -> StoreError {
    StoreError::CorruptData("automatic wake cursor has no observation in its root session".into())
}

/// A cursor read or staged change. Dropping this value before commit rolls back
/// any staged change, including queries already handed to the SQLite worker.
#[must_use = "a prepared wake cursor change is rolled back unless committed"]
pub struct PreparedAutomaticWakeCursor<T> {
    transaction: Option<sqlx::Transaction<'static, sqlx::Sqlite>>,
    value: T,
}

impl<T> PreparedAutomaticWakeCursor<T> {
    /// Once admitted, await the commit without racing a caller deadline. Its
    /// outcome determines who owns any retained delivery artifact.
    pub async fn commit(self) -> StoreResult<T> {
        if let Some(transaction) = self.transaction {
            transaction.commit().await?;
        }
        Ok(self.value)
    }
}
