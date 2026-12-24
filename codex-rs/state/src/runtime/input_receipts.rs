use super::StateRuntime;
use codex_protocol::ThreadId;
use sqlx::Row;

/// An immutable RPC admission identity. A reserved row with no payload has an
/// uncertain/rejected core outcome and must never authorize another execution.
#[derive(Clone, Debug)]
pub struct InputReceipt {
    pub kind: String,
    pub scope: String,
    pub client_id: String,
    pub fingerprint: String,
    pub turn_id: String,
    pub payload: Option<String>,
    /// Execution was revoked; retain only for canonical-to-UI repair.
    pub repair_only: bool,
}

impl InputReceipt {
    fn from_row(row: sqlx::sqlite::SqliteRow) -> Self {
        Self {
            kind: row.get("kind"),
            scope: row.get("scope"),
            client_id: row.get("client_id"),
            fingerprint: row.get("fingerprint"),
            turn_id: row.get("turn_id"),
            payload: row.get("payload"),
            repair_only: row.get::<bool, _>("consumed") && row.get::<&str, _>("kind") == "steer",
        }
    }
}

const CONSUME_INPUT_RECEIPT_SQL: &str = "UPDATE input_receipts SET consumed = 1, payload = NULL WHERE thread_id = ? AND kind = ? AND scope = ? AND client_id = ? AND turn_id = ? AND fingerprint = ?";

impl StateRuntime {
    /// Keep proven rejection evidence, but release only its unaccepted start key.
    pub async fn reject_unaccepted_start_receipt(&self, thread_id: ThreadId, turn_id: &str) -> anyhow::Result<()> {
        sqlx::query("UPDATE input_receipts SET kind = 'rejected_start', scope = turn_id, consumed = 1 WHERE thread_id = ? AND kind = 'start' AND turn_id = ? AND payload IS NULL")
            .bind(thread_id.to_string()).bind(turn_id)
            .execute(&self.input_receipts_pool().await?).await?;
        Ok(())
    }
    async fn input_receipts_pool(&self) -> anyhow::Result<sqlx::SqlitePool> {
        let pool = self.input_receipts_pool.get_or_try_init(|| async {
            anyhow::ensure!(
                !self.pool.is_closed() && !self.is_closing(),
                "state runtime is closing"
            );
            // Admissions must survive a crash before model/tool work. EXTRA is
            // FULL in WAL and also syncs the directory in rollback-journal DELETE
            // mode. Use it only on the dedicated writer for this same database.
            let options = self.pool.connect_options().as_ref().clone()
                .synchronous(sqlx::sqlite::SqliteSynchronous::Extra);
            let connected = sqlx::sqlite::SqlitePoolOptions::new().max_connections(1)
                .connect_with(options).await?;
            Ok::<_, anyhow::Error>(Some(connected))
        }).await?;
        anyhow::ensure!(
            !self.pool.is_closed() && !self.is_closing(),
            "state runtime is closing"
        );
        pool.clone().ok_or_else(|| anyhow::anyhow!("state runtime is closing"))
    }

    /// Durable exact membership for historical mailbox acknowledgement,
    /// separate from pending RPC input receipt selection and cancellation.
    pub async fn mailbox_history_contains(
        &self, thread: ThreadId, id: &str,
    ) -> anyhow::Result<bool> {
        let found: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM mailbox_history_ids WHERE thread_id = ? AND message_id = ?)",
        )
        .bind(thread.to_string()).bind(id).fetch_one(self.pool.as_ref()).await?;
        Ok(found)
    }

    pub async fn index_mailbox_history(
        &self, thread: ThreadId, ids: &[String],
    ) -> anyhow::Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let thread = thread.to_string();
        let pool = self.input_receipts_pool().await?;
        for batch in ids.chunks(128) {
            let mut query = sqlx::QueryBuilder::new(
                "INSERT INTO mailbox_history_ids (thread_id, message_id) ",
            );
            query.push_values(batch, |mut row, id| {
                row.push_bind(&thread).push_bind(id);
            });
            query.push(" ON CONFLICT DO NOTHING").build().execute(&pool).await?;
        }
        Ok(())
    }

    pub async fn input_receipt(
        &self, thread_id: ThreadId, kind: &str, scope: &str, client_id: &str,
    ) -> anyhow::Result<Option<InputReceipt>> {
        let row = sqlx::query("SELECT kind, scope, client_id, fingerprint, turn_id, payload, consumed FROM input_receipts WHERE thread_id = ? AND kind = ? AND scope = ? AND client_id = ?")
            .bind(thread_id.to_string()).bind(kind).bind(scope).bind(client_id)
            .fetch_optional(self.pool.as_ref()).await?;
        Ok(row.map(InputReceipt::from_row))
    }

    /// Recover only missing keys. Never replace an intact admission receipt.
    pub async fn fence_recovered_starts(
        &self, thread_id: ThreadId, starts: &[(&str, &str)],
    ) -> anyhow::Result<()> {
        if starts.is_empty() { return Ok(()) }
        let thread = thread_id.to_string();
        let pool = self.input_receipts_pool().await?;
        for rows in starts.chunks(128) {
            let mut query = sqlx::QueryBuilder::new(
                "INSERT INTO input_receipts (thread_id, kind, scope, client_id, fingerprint, turn_id, consumed) ",
            );
            query.push_values(rows, |mut row, &(client_id, turn_id)| {
                row.push_bind(&thread).push("'start'").push("''").push_bind(client_id)
                    .push("''").push_bind(turn_id).push("1");
            });
            query.push(" ON CONFLICT DO NOTHING").build().execute(&pool).await?;
        }
        Ok(())
    }

    pub async fn reserve_input_receipt(
        &self, thread_id: ThreadId, receipt: &InputReceipt,
    ) -> anyhow::Result<bool> {
        self.insert_input_receipt(thread_id, receipt, /*consumed*/ false).await
    }

    /// A replay alias occupies the same identity key, but carries no execution or
    /// cold-recovery obligation. Insert it already consumed in the same write.
    pub async fn insert_input_replay_alias(
        &self, thread_id: ThreadId, receipt: &InputReceipt,
    ) -> anyhow::Result<bool> {
        self.insert_input_receipt(thread_id, receipt, /*consumed*/ true).await
    }

    async fn insert_input_receipt(
        &self, thread_id: ThreadId, receipt: &InputReceipt, consumed: bool,
    ) -> anyhow::Result<bool> {
        let result = sqlx::query("INSERT INTO input_receipts (thread_id, kind, scope, client_id, fingerprint, turn_id, payload, consumed) VALUES (?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT DO NOTHING")
            .bind(thread_id.to_string()).bind(&receipt.kind).bind(&receipt.scope)
            .bind(&receipt.client_id).bind(&receipt.fingerprint).bind(&receipt.turn_id).bind(&receipt.payload)
            .bind(consumed)
            .execute(&self.input_receipts_pool().await?).await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn accept_input_receipt(
        &self, thread_id: ThreadId, kind: &str, scope: &str, client_id: &str,
        turn_id: &str, payload: &str,
    ) -> anyhow::Result<()> {
        let result = sqlx::query("UPDATE input_receipts SET payload = ? WHERE thread_id = ? AND kind = ? AND scope = ? AND client_id = ? AND turn_id = ? AND payload IS NULL AND consumed = 0")
            .bind(payload).bind(thread_id.to_string()).bind(kind).bind(scope).bind(client_id).bind(turn_id)
            .execute(&self.input_receipts_pool().await?).await?;
        anyhow::ensure!(result.rows_affected() == 1, "input receipt is not a fresh admission");
        Ok(())
    }

    pub async fn pending_input_receipts(&self, thread_id: ThreadId) -> anyhow::Result<Vec<InputReceipt>> {
        let rows = sqlx::query("SELECT kind, scope, client_id, fingerprint, turn_id, payload, consumed FROM input_receipts WHERE thread_id = ? AND (payload IS NOT NULL OR (kind = 'start' AND consumed = 0)) ORDER BY rowid")
            .bind(thread_id.to_string()).fetch_all(self.pool.as_ref()).await?;
        Ok(rows.into_iter().map(InputReceipt::from_row).collect())
    }

    pub async fn consume_input_receipt(&self, thread_id: ThreadId, receipt: &InputReceipt) -> anyhow::Result<()> {
        // An unaccepted start key can be reused after rejection. A delayed
        // recovery consumer may only consume the original admission.
        sqlx::query(CONSUME_INPUT_RECEIPT_SQL)
            .bind(thread_id.to_string()).bind(&receipt.kind).bind(&receipt.scope).bind(&receipt.client_id)
            .bind(&receipt.turn_id).bind(&receipt.fingerprint)
            .execute(&self.input_receipts_pool().await?).await?;
        Ok(())
    }

    /// Consume several original admissions in one durable commit: all of them
    /// or none. The caller's history barrier must already cover every receipt.
    pub async fn consume_input_receipts(&self, thread_id: ThreadId, receipts: &[&InputReceipt]) -> anyhow::Result<()> {
        self.settle_input_receipts(thread_id, receipts, None).await
    }

    /// A successor can own steers admitted on earlier turns. Revoke only
    /// those exact pending keys, never a recorded prompt's UI-repair source.
    pub async fn cancel_pending_turn_input(
        &self, thread_id: ThreadId, turn_id: &str, steers: &[&InputReceipt],
    ) -> anyhow::Result<()> {
        self.settle_input_receipts(thread_id, steers, Some(turn_id)).await
    }

    async fn settle_input_receipts(
        &self, thread_id: ThreadId, receipts: &[&InputReceipt], cancelled_turn: Option<&str>,
    ) -> anyhow::Result<()> {
        if receipts.is_empty() && cancelled_turn.is_none() {
            return Ok(());
        }
        let thread_id = thread_id.to_string();
        let mut tx = self.input_receipts_pool().await?.begin_with("BEGIN IMMEDIATE").await?;
        if let Some(turn_id) = cancelled_turn {
            sqlx::query("UPDATE input_receipts SET consumed = 1 WHERE thread_id = ? AND turn_id = ? AND kind = 'start' AND payload IS NULL")
                .bind(&thread_id).bind(turn_id).execute(&mut *tx).await?;
        }
        // Mark cancelled steers non-runnable immediately, without discarding
        // spans needed by a racing append. Only durable UI settlement clears them.
        let settle = if cancelled_turn.is_some() {
            "UPDATE input_receipts SET consumed = 1 WHERE thread_id = ? AND kind = ? AND scope = ? AND client_id = ? AND turn_id = ? AND fingerprint = ?"
        } else {
            CONSUME_INPUT_RECEIPT_SQL
        };
        for receipt in receipts {
            sqlx::query(settle)
                .bind(&thread_id).bind(&receipt.kind).bind(&receipt.scope).bind(&receipt.client_id)
                .bind(&receipt.turn_id).bind(&receipt.fingerprint)
                .execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn cancel_turn_input_receipts(&self, thread_id: ThreadId, turn_id: &str) -> anyhow::Result<()> {
        // Accepted start payloads must reach the nonexecuting cold-recovery
        // history/artifact barrier before consumption. Revoke steering and
        // unaccepted reservations without erasing that accepted source.
        sqlx::query("UPDATE input_receipts SET consumed = 1 WHERE thread_id = ? AND turn_id = ? AND (kind != 'start' OR payload IS NULL)")
            .bind(thread_id.to_string()).bind(turn_id)
            .execute(&self.input_receipts_pool().await?).await?;
        Ok(())
    }
}
