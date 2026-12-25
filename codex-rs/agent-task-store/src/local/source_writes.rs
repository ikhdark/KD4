//! Owns the optimistic retry that promotes a source-reading snapshot to the SQLite writer.

use std::future::Future;
use std::pin::Pin;
use std::time::Instant;

use crate::StoreError;
use crate::StoreResult;

fn record_coordination_timing(
    operation: &'static str,
    phase: &'static str,
    started_at: Instant,
    error: Option<&sqlx::Error>,
) {
    let elapsed_ms = started_at.elapsed().as_secs_f64() * 1_000.0;
    let contention = error.and_then(crate::error::sqlite_contention);
    tracing::info!(
        target: "codex_agent_task_store::coordination",
        operation,
        phase,
        elapsed_ms,
        sqlite_contention = contention.map(|(family, _)| family.as_str()),
        sqlite_extended_code = contention.map(|(_, code)| code),
        "agent-task coordination timing"
    );
    if let Some((sqlite_contention, sqlite_extended_code)) = contention {
        tracing::warn!(
            target: "codex_agent_task_store::coordination",
            operation,
            phase,
            elapsed_ms,
            sqlite_contention = sqlite_contention.as_str(),
            sqlite_extended_code,
            "agent-task SQLite contention"
        );
    }
}

// WAL read snapshots do not reserve the home-wide writer while hashing source.
// A write cannot promote a snapshot that another connection has superseded.
// Retry only an explicitly marked promotion failure before publication, then
// retain the original eager path as a bounded progress guarantee under churn.
pub(super) async fn source_sensitive_write<'a, T>(
    mut operation: impl FnMut(bool) -> Pin<Box<dyn Future<Output = StoreResult<T>> + Send + 'a>>
        + Send,
) -> StoreResult<T> {
    const OPTIMISTIC_ATTEMPTS: usize = 2;
    for _ in 0..OPTIMISTIC_ATTEMPTS {
        let started_at = Instant::now();
        match operation(false).await {
            Err(StoreError::SourceSnapshotContention(error)) => record_coordination_timing(
                "source_sensitive_write", "optimistic_promotion", started_at, Some(&error),
            ),
            result => return result,
        }
    }
    operation(true).await
}

pub(super) fn source_promotion_error(error: StoreError) -> StoreError {
    match error {
        StoreError::Sql(error)
            if matches!(
                crate::error::sqlite_contention(&error),
                Some((crate::error::SqliteContention::Busy, _))
            ) =>
        {
            StoreError::SourceSnapshotContention(error)
        }
        error => error,
    }
}
