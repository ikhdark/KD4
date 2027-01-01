//! Owns the binding of one state database to one rollout home.

use std::path::Path;

use super::super::*;

fn bound_to_other_home(bound: &str) -> String {
    format!(
        "state database is already bound to rollout home {bound}; {} beside it has the same binding and the queued prompts, so a new state database takes it over again",
        crate::runtime::thread_queues::QUEUE_DATABASE,
    )
}

impl StateRuntime {
    /// Bind this database to one canonical rollout home. A separate SQLite
    /// directory is supported; using one DB as the catalog for two homes is not.
    /// After binding, another home cannot adopt this database.
    pub async fn bind_thread_index_rollout_root(
        &self,
        canonical_root: &Path,
    ) -> anyhow::Result<()> {
        let root = canonical_root.to_str().ok_or_else(|| {
            anyhow::anyhow!("thread index rollout home is not a UTF-8 path")
        })?;
        const ROOT_QUERY: &str = "SELECT rollout_root FROM backfill_state WHERE id = 1";
        if let Some(bound) = sqlx::query_scalar::<_, Option<String>>(ROOT_QUERY)
            .fetch_one(self.pool.as_ref())
            .await?
        {
            anyhow::ensure!(bound == root, bound_to_other_home(&bound));
            return Ok(());
        }

        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if let Some(bound) = sqlx::query_scalar::<_, Option<String>>(ROOT_QUERY)
            .fetch_one(&mut *tx)
            .await?
        {
            anyhow::ensure!(bound == root, bound_to_other_home(&bound));
            tx.commit().await?;
            return Ok(());
        }

        sqlx::query("UPDATE backfill_state SET rollout_root = ? WHERE id = 1")
            .bind(root)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
}
