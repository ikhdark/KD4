//! Owns the metrics that one backfill pass reports.

use codex_state::BackfillStats;

pub(super) enum BackfillMetricStatus {
    Upserted,
    Failed,
    Success,
    PartialFailure,
}

impl BackfillMetricStatus {
    pub(super) fn tag(self) -> (&'static str, &'static str) {
        let value = match self {
            Self::Upserted => "upserted",
            Self::Failed => "failed",
            Self::Success => "success",
            Self::PartialFailure => "partial_failure",
        };
        ("status", value)
    }
}

pub(super) fn finish_backfill_timer(timer: codex_otel::Timer, stats: Option<&BackfillStats>) {
    let tag = stats.map(|stats| {
        match (stats.failed, stats.upserted) {
            (0, _) => BackfillMetricStatus::Success,
            (_, 0) => BackfillMetricStatus::Failed,
            _ => BackfillMetricStatus::PartialFailure,
        }
        .tag()
    });
    if let Err(error) = timer.finish(tag.as_slice()) {
        tracing::error!(target: super::super::LOG_TARGET, %error, "backfill duration metric failed");
    }
}
