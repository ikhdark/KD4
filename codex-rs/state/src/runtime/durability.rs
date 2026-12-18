//! Temporary SQLite durability for commits that must precede filesystem publication.

use super::StateRuntime;
use sqlx::Sqlite;
use tracing::warn;

// Restore the checked-out connection's original mode for normal pool use.
// If any await is cancelled while dirty, or restoration cannot be proved,
// dispose of that connection without returning it to another borrower.
pub(super) struct ExtraDurabilityConnection {
    pub(super) connection: sqlx::pool::PoolConnection<Sqlite>,
    restore_sql: Option<&'static str>,
}

impl ExtraDurabilityConnection {
    pub(super) async fn restore(mut self) {
        if let Some(sql) = self.restore_sql {
            match sqlx::query(sql)
                .persistent(false)
                .execute(&mut *self.connection)
                .await
            {
                Ok(_) => self.restore_sql = None,
                Err(error) => warn!(target: "codex_state::runtime::threads", %error, "failed to restore state connection durability"),
            }
        }
    }
}

impl Drop for ExtraDurabilityConnection {
    fn drop(&mut self) {
        if self.restore_sql.is_some() {
            self.connection.close_on_drop();
        }
    }
}

impl StateRuntime {
    /// Use this for commits that must survive power loss across a separate
    /// filesystem operation. EXTRA is FULL in WAL and also syncs the directory
    /// in rollback-journal DELETE mode.
    pub(super) async fn acquire_extra_durability_connection(
        &self,
    ) -> anyhow::Result<ExtraDurabilityConnection> {
        let mut connection = self.pool.acquire().await?;
        // PRAGMAs must be prepared afresh: SQLite can resolve them at prepare time.
        let previous: i64 = sqlx::query_scalar("PRAGMA synchronous")
            .persistent(false)
            .fetch_one(&mut *connection)
            .await?;
        let restore_sql = match previous {
            0 => Some("PRAGMA synchronous = OFF"),
            1 => Some("PRAGMA synchronous = NORMAL"),
            2 => Some("PRAGMA synchronous = FULL"),
            3 => None,
            _ => anyhow::bail!("unknown SQLite synchronous mode {previous}"),
        };
        let mut owned = ExtraDurabilityConnection {
            connection,
            restore_sql,
        };
        if restore_sql.is_some() {
            sqlx::query("PRAGMA synchronous = EXTRA")
                .persistent(false)
                .execute(&mut *owned.connection)
                .await?;
        }
        Ok(owned)
    }
}
