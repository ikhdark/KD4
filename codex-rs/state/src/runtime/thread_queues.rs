use super::StateRuntime;
use codex_protocol::ThreadId;

impl StateRuntime {
    /// The caller holds the per-thread queue lock across read/modify/write.
    pub async fn read_thread_queue(&self, thread_id: ThreadId) -> anyhow::Result<Option<String>> {
        Ok(
            sqlx::query_scalar("SELECT payload FROM thread_queues WHERE thread_id = ?")
                .bind(thread_id.to_string())
                .fetch_optional(self.pool.as_ref())
                .await?,
        )
    }

    /// Read just the published revision of locally subscribed queues.
    pub async fn read_thread_queue_revisions(
        &self,
        thread_ids: &[ThreadId],
    ) -> anyhow::Result<Vec<(ThreadId, u64)>> {
        let mut revisions = Vec::new();
        for chunk in thread_ids.chunks(64) {
            let mut query = sqlx::QueryBuilder::new(
                // The JSON text operator preserves unsigned revisions above
                // SQLite's signed integer range instead of converting them to REAL.
                "SELECT q.thread_id, q.payload -> '$.revision'
                 FROM thread_queues q JOIN threads t ON q.thread_id = t.id
                 WHERE t.archived = 0 AND json_valid(q.payload) AND q.thread_id IN (",
            );
            {
                let mut values = query.separated(", ");
                for id in chunk {
                    values.push_bind(id.to_string());
                }
            }
            query.push(")");
            for (id, revision) in query
                .build_query_as::<(String, Option<String>)>()
                .fetch_all(self.pool.as_ref())
                .await?
            {
                if let (Ok(id), Some(revision)) = (ThreadId::from_string(&id), revision)
                    && let Ok(revision) = revision.parse()
                {
                    revisions.push((id, revision));
                }
            }
        }
        Ok(revisions)
    }

    /// Persist only for an existing, unarchived thread. This also fences a queue
    /// write racing thread deletion or archival.
    pub async fn write_thread_queue(
        &self,
        thread_id: ThreadId,
        payload: &str,
    ) -> anyhow::Result<()> {
        let result = sqlx::query(
            "INSERT INTO thread_queues (thread_id, payload)
             SELECT id, ? FROM threads WHERE id = ? AND archived = 0
             ON CONFLICT(thread_id) DO UPDATE SET payload = excluded.payload",
        )
        .bind(payload)
        .bind(thread_id.to_string())
        .execute(self.pool.as_ref())
        .await?;
        anyhow::ensure!(result.rows_affected() == 1, "thread not found or archived");
        Ok(())
    }
}

