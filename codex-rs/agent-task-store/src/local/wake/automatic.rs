//! Stage and commit automatic wake cursors together with delivery receipts.
use crate::local::*;

impl LocalAgentTaskStore {
    /// Prepare acquisition together with the preceding delivery receipt from
    /// the same cursor snapshot. A new cursor is not visible until commit.
    pub async fn prepare_automatic_wake_cursor(
        &self,
        root_session_id: String,
        consuming_agent_path: String,
    ) -> StoreResult<PreparedAutomaticWakeCursor<(Option<WakeEventId>, Option<String>)>> {
        if root_session_id.trim().is_empty() || consuming_agent_path.trim().is_empty() {
            return Err(StoreError::InvalidAssignment(
                "automatic wake cursor keys cannot be empty".to_string(),
            ));
        }
        const SELECT_CURSOR: &str = "SELECT c.event_id, c.delivery_json,
                o.wake_event_id IS NOT NULL AS observation_exists
             FROM automatic_wake_cursors c
             LEFT JOIN observations o ON o.wake_event_id = c.event_id
                 AND o.root_session_id = c.root_session_id
             WHERE c.root_session_id = ? AND c.consuming_agent_path = ?";
        let decode_cursor = |row: &sqlx::sqlite::SqliteRow| -> StoreResult<Option<WakeEventId>> {
            let Some(value) = row.get::<Option<String>, _>("event_id") else {
                return Ok(None);
            };
            let event_id = parse_persisted_id(&value, "automatic_wake_cursors.event_id")?;
            if !row.get::<bool, _>("observation_exists") {
                return Err(missing_automatic_wake_observation());
            }
            Ok(Some(event_id))
        };
        // Existing cursors are read-only observations. Do not wait for a
        // maintenance writer on the existing-cursor path.
        if let Some(row) = sqlx::query(SELECT_CURSOR)
            .bind(&root_session_id)
            .bind(&consuming_agent_path)
            .fetch_optional(&self.pool)
            .await?
        {
            let event_id = decode_cursor(&row)?;
            return Ok(PreparedAutomaticWakeCursor {
                transaction: None,
                value: (event_id, row.get("delivery_json")),
            });
        }
        let mut transaction = self.pool.begin().await?;
        // Reserve the writer before sampling the initial watermark. Upgrading a
        // read snapshot after concurrent mailbox writes fails with SQLITE_BUSY_SNAPSHOT.
        sqlx::query("UPDATE automatic_wake_cursors SET updated_at = updated_at WHERE root_session_id = ? AND consuming_agent_path = ?")
            .bind(&root_session_id)
            .bind(&consuming_agent_path)
            .execute(&mut *transaction)
            .await?;
        if let Some(row) = sqlx::query(SELECT_CURSOR)
            .bind(&root_session_id)
            .bind(&consuming_agent_path)
            .fetch_optional(&mut *transaction)
            .await?
        {
            let event_id = decode_cursor(&row)?;
            return Ok(PreparedAutomaticWakeCursor {
                transaction: Some(transaction),
                value: (event_id, row.get("delivery_json")),
            });
        }

        let snapshot_before = sqlx::query(
            "SELECT wake_event_id AS event_id FROM observations
             WHERE root_session_id = ?
               AND wake_sequence >= (SELECT retained_from_sequence FROM wake_streams WHERE root_session_id = ?)
             ORDER BY wake_sequence DESC
             LIMIT 1 OFFSET ?",
        )
        .bind(&root_session_id)
        .bind(&root_session_id)
        .bind(MAX_WAKE_EVENTS_PER_READ as i64)
        .fetch_optional(&mut *transaction)
        .await?
        .map(|row| row.get::<String, _>("event_id"));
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
        let row = sqlx::query(SELECT_CURSOR)
            .bind(&root_session_id)
            .bind(&consuming_agent_path)
            .fetch_one(&mut *transaction)
            .await?;
        let stored = decode_cursor(&row)?;
        Ok(PreparedAutomaticWakeCursor {
            transaction: Some(transaction),
            value: (stored, None),
        })
    }

    async fn prepare_automatic_wake_cursor_change(
        &self,
        root_session_id: String,
        consuming_agent_path: String,
        expected: Option<WakeEventId>,
        next: WakeEventId,
        delivery_json: Option<String>,
    ) -> StoreResult<PreparedAutomaticWakeCursor<bool>> {
        async fn wake_event_sequence_tx(
            transaction: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
            root_session_id: &str,
            event_id: WakeEventId,
        ) -> StoreResult<Option<i64>> {
            Ok(sqlx::query_scalar(
                "SELECT wake_sequence FROM observations WHERE wake_event_id = ? AND root_session_id = ?",
            )
            .bind(event_id.to_string())
            .bind(root_session_id)
            .fetch_optional(&mut **transaction)
            .await?)
        }

        if root_session_id.trim().is_empty() || consuming_agent_path.trim().is_empty() {
            return Err(StoreError::InvalidAssignment(
                "automatic wake cursor keys cannot be empty".to_string(),
            ));
        }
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
        let stored = row.get::<Option<String>, _>("event_id");
        let next_is_current = expected == Some(next);
        let expected = expected.map(|value| value.to_string());
        if stored != expected {
            return Ok(PreparedAutomaticWakeCursor {
                transaction: Some(transaction),
                value: false,
            });
        }
        let next_sequence = wake_event_sequence_tx(&mut transaction, &root_session_id, next)
            .await?
            .ok_or_else(|| {
                // The matching stored cursor also names this observation.
                if next_is_current {
                    missing_automatic_wake_observation()
                } else {
                    StoreError::InvalidWakeWatermark(next.to_string())
                }
            })?;
        if let Some(stored) = stored {
            let current = parse_persisted_id(&stored, "automatic_wake_cursors.event_id")?;
            let current_sequence =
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

    pub fn automatic_wake_cursor(
        &self,
        root_session_id: String,
        consuming_agent_path: String,
    ) -> TaskStoreFuture<'_, Option<WakeEventId>> {
        Box::pin(async move {
            let (event_id, _) = self
                .prepare_automatic_wake_cursor(root_session_id, consuming_agent_path)
                .await?
                .commit()
                .await?;
            Ok(event_id)
        })
    }

    pub fn compare_and_swap_automatic_wake_cursor(
        &self,
        root_session_id: String,
        consuming_agent_path: String,
        expected: Option<WakeEventId>,
        next: WakeEventId,
    ) -> TaskStoreFuture<'_, bool> {
        Box::pin(async move {
            self.prepare_automatic_wake_cursor_change(
                root_session_id,
                consuming_agent_path,
                expected,
                next,
                None,
            )
            .await?
            .commit()
            .await
        })
    }

    pub fn publish_automatic_wake_delivery(
        &self,
        root_session_id: String,
        consuming_agent_path: String,
        expected: Option<WakeEventId>,
        next: WakeEventId,
        delivery_json: String,
    ) -> TaskStoreFuture<'_, bool> {
        Box::pin(async move {
            self.prepare_automatic_wake_delivery(
                root_session_id,
                consuming_agent_path,
                expected,
                next,
                delivery_json,
            )
            .await?
            .commit()
            .await
        })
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
        self.prepare_automatic_wake_cursor_change(
            root_session_id,
            consuming_agent_path,
            expected,
            next,
            Some(delivery_json),
        )
        .await
    }

    pub fn automatic_wake_delivery(
        &self,
        root_session_id: String,
        consuming_agent_path: String,
    ) -> TaskStoreFuture<'_, Option<String>> {
        Box::pin(async move {
            let row = sqlx::query("SELECT delivery_json FROM automatic_wake_cursors WHERE root_session_id = ? AND consuming_agent_path = ?")
                .bind(root_session_id).bind(consuming_agent_path).fetch_optional(&self.pool).await?;
            Ok(row.and_then(|row| row.get::<Option<String>, _>("delivery_json")))
        })
    }
}

fn missing_automatic_wake_observation() -> StoreError {
    StoreError::CorruptData("automatic wake cursor has no observation in its root session".into())
}
