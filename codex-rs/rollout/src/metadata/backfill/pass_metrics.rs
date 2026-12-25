//! Owns the metrics that one backfill pass reports.

use codex_state::BackfillStats;
use codex_state::DB_METRIC_BACKFILL;
use super::BackfillPassReport;
use tracing::info;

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

pub(super) async fn report_pass(
    metric_client: Option<codex_otel::MetricsClient>,
    timer: Option<codex_otel::Timer>,
    stats: BackfillStats,
    report: BackfillPassReport,
    payload_gaps: usize,
) {
    info!(target: super::super::LOG_TARGET,
        "state db backfill scanned={}, extracted={}, unchanged={}, upserted={}, failed={}, payload_gaps={}",
        stats.scanned, report.extracted, report.unchanged, stats.upserted, stats.failed, payload_gaps
    );
    if metric_client.is_some() || timer.is_some() {
        // SDK instrument creation and measurement may take shared SDK locks or
        // invoke configured tracing subscribers. Keep these synchronous operations
        // off the executor that drives embedded archive/startup backfill.
        let _ = tokio::task::spawn_blocking(move || {
            if let Some(metric_client) = metric_client {
                for (status, count) in [
                    (BackfillMetricStatus::Upserted, stats.upserted),
                    (BackfillMetricStatus::Failed, stats.failed),
                ] {
                    let _ = metric_client.counter(DB_METRIC_BACKFILL, count as i64, &[status.tag()]);
                }
            }
            if let Some(timer) = timer {
                finish_backfill_timer(timer, Some(&stats));
            }
        })
        .await;
    }
}
