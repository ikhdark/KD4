//! Owns the binding of one state database to one rollout home.

use std::path::Path;
use std::path::PathBuf;

use super::super::*;

const BOUND_TO_OTHER_HOME: &str = "state database is already bound to rollout home";

impl StateRuntime {
    /// Bind this database to one canonical rollout home. A separate SQLite
    /// directory is supported; using one DB as the catalog for two homes is not.
    /// Legacy rows are inspected once, at first adoption. A row written earlier
    /// by a process with another home stays exactly as recorded and is reported;
    /// refusing to bind would strand this home's own catalog. After binding,
    /// another home cannot adopt this database.
    pub async fn bind_thread_index_rollout_root(
        &self,
        canonical_root: &Path,
        supported_roots: &[PathBuf],
    ) -> anyhow::Result<()> {
        let root = canonical_root.to_str().ok_or_else(|| {
            anyhow::anyhow!("thread index rollout home is not a UTF-8 path")
        })?;
        const ROOT_QUERY: &str = "SELECT rollout_root FROM backfill_state WHERE id = 1";
        if let Some(bound) = sqlx::query_scalar::<_, Option<String>>(ROOT_QUERY)
            .fetch_one(self.pool.as_ref())
            .await?
        {
            anyhow::ensure!(bound == root, "{BOUND_TO_OTHER_HOME} {bound}");
            return Ok(());
        }

        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await?;
        if let Some(bound) = sqlx::query_scalar::<_, Option<String>>(ROOT_QUERY)
            .fetch_one(&mut *tx)
            .await?
        {
            anyhow::ensure!(bound == root, "{BOUND_TO_OTHER_HOME} {bound}");
            tx.commit().await?;
            return Ok(());
        }

        let mut foreign_rows = 0usize;
        let mut cursor = String::new();
        loop {
            let rows: Vec<(String, String)> = sqlx::query_as(
                "SELECT id, rollout_path FROM threads WHERE id > ? ORDER BY id LIMIT 256",
            )
            .bind(&cursor)
            .fetch_all(&mut *tx)
            .await?;
            if rows.is_empty() {
                break;
            }
            for (id, path) in rows {
                let inside_home = supported_roots.iter().any(|root| {
                    Path::new(&path).strip_prefix(root).is_ok_and(|relative| {
                        let mut components = relative.components().peekable();
                        components.peek().is_some()
                            && components.all(|component| matches!(component, std::path::Component::Normal(_)))
                    })
                });
                if !inside_home {
                    if foreign_rows == 0 {
                        tracing::warn!(
                            target: super::LOG_TARGET, thread_id = %id,
                            rollout_path = %path,
                            "thread index predates its rollout home binding and lists a rollout outside that home"
                        );
                    }
                    foreign_rows += 1;
                }
                cursor = id;
            }
        }
        if foreign_rows > 0 {
            tracing::warn!(
                target: super::LOG_TARGET, foreign_rows,
                rollout_home = root,
                "bound thread index with legacy rows outside its rollout home; they stay as recorded and this home's backfill does not cover them"
            );
        }

        sqlx::query("UPDATE backfill_state SET rollout_root = ? WHERE id = 1")
            .bind(root)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
}
