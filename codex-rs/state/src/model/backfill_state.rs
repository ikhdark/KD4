use anyhow::Result;
use chrono::DateTime;
use chrono::Utc;
use sqlx::Row;
use sqlx::sqlite::SqliteRow;

/// Statistics about a backfill operation.
#[derive(Debug, Clone)]
pub struct BackfillStats {
    /// The number of rollout files scanned.
    pub scanned: usize,
    /// The number of rows upserted successfully.
    pub upserted: usize,
    /// The number of rows that failed to upsert.
    pub failed: usize,
}

/// A rollout that the thread index settled without reading it: the file is on disk, but
/// its bytes yield no thread metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnreadableRollout {
    pub path: std::path::PathBuf,
    pub cause: String,
}

/// One successful lease admission. Each reacquisition creates a new identity.
#[derive(Debug, Clone)]
pub struct BackfillClaim {
    pub(crate) token: String,
    pub last_watermark: Option<String>,
}

/// Persisted lifecycle state for rollout metadata backfill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackfillState {
    /// Current lifecycle status.
    pub status: BackfillStatus,
    /// Last processed rollout watermark.
    pub last_watermark: Option<String>,
    /// Last successful completion time.
    pub last_success_at: Option<DateTime<Utc>>,
}

impl BackfillState {
    /// Thread rows and spawn edges have covered the rollouts on disk at least once. A later
    /// refresh pass reconciles newer writers without withdrawing this.
    pub fn coverage_certified(&self) -> bool {
        self.last_success_at.is_some()
    }

    pub(crate) fn try_from_row(row: &SqliteRow) -> Result<Self> {
        let status: String = row.try_get("status")?;
        let last_success_at = row
            .try_get::<Option<i64>, _>("last_success_at")?
            .map(epoch_seconds_to_datetime)
            .transpose()?;
        Ok(Self {
            status: BackfillStatus::parse(status.as_str())?,
            last_watermark: row.try_get("last_watermark")?,
            last_success_at,
        })
    }
}

/// Backfill lifecycle status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::VariantArray)]
pub enum BackfillStatus {
    Pending,
    Running,
    Complete,
}

impl BackfillStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            BackfillStatus::Pending => "pending",
            BackfillStatus::Running => "running",
            BackfillStatus::Complete => "complete",
        }
    }

    pub fn parse(value: &str) -> Result<Self> {
        <Self as strum::VariantArray>::VARIANTS
            .iter()
            .copied()
            .find(|status| status.as_str() == value)
            .ok_or_else(|| anyhow::anyhow!("invalid backfill status: {value}"))
    }
}

fn epoch_seconds_to_datetime(secs: i64) -> Result<DateTime<Utc>> {
    DateTime::<Utc>::from_timestamp(secs, 0)
        .ok_or_else(|| anyhow::anyhow!("invalid unix timestamp: {secs}"))
}
