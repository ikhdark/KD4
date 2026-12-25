//! Owns what one pass has settled, and how far its durable watermark may advance.

use std::path::PathBuf;

use codex_state::BackfillStats;

use super::BackfillPass;
use super::BackfillPassReport;
use super::discovery::BackfillRolloutPath;
use super::memo::BackfillMemoEntry;

pub(super) struct PassProgress {
    pub(super) stats: BackfillStats,
    pub(super) report: BackfillPassReport,
    pub(super) payload_gaps: usize,
    pub(super) memo_updates: Vec<(PathBuf, Option<BackfillMemoEntry>)>,
    pub(super) contiguous_watermark: Option<String>,
    checkpointed_watermark: Option<String>,
    pub(super) last_checkpoint: std::time::Instant,
    pub(super) coverage_revoked: bool,
    pub(super) unresolved_failures: bool,
    pub(super) stopped: bool,
}

impl PassProgress {
    pub(super) fn resume_from(last_watermark: Option<String>) -> Self {
        Self {
            stats: BackfillStats {
                scanned: 0,
                upserted: 0,
                failed: 0,
            },
            report: BackfillPassReport::default(),
            payload_gaps: 0,
            memo_updates: Vec::new(),
            contiguous_watermark: last_watermark.clone(),
            checkpointed_watermark: last_watermark,
            last_checkpoint: std::time::Instant::now(),
            coverage_revoked: false,
            unresolved_failures: false,
            stopped: false,
        }
    }

    pub(super) fn record_failure(&mut self) {
        self.stats.failed = self.stats.failed.saturating_add(1);
        self.unresolved_failures = true;
    }

    /// Advance through a settled rollout, but never past an earlier failure.
    pub(super) fn settle_through(&mut self, rollout: &BackfillRolloutPath) {
        if !self.unresolved_failures {
            self.contiguous_watermark = Some(rollout.watermark.clone());
        }
    }

    pub(super) async fn checkpoint(&mut self, pass: BackfillPass<'_>) -> anyhow::Result<()> {
        if let Some(watermark) = self.contiguous_watermark.as_deref()
            && self.checkpointed_watermark.as_deref() != Some(watermark)
        {
            pass.runtime.checkpoint_backfill_claim(pass.claim, watermark).await?;
            self.checkpointed_watermark = Some(watermark.to_owned());
        }
        Ok(())
    }
}
