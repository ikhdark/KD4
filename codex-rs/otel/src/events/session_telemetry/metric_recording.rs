//! Records metrics with the session's tags.

use std::time::Duration;

use opentelemetry_sdk::metrics::data::ResourceMetrics;

use crate::metrics::MetricTags;
use crate::metrics::MetricsClient;
use crate::metrics::MetricsError;
use crate::metrics::Result as MetricsResult;
use crate::metrics::SessionMetricTagValues;
use crate::metrics::runtime_metrics::RuntimeMetricsSummary;
use crate::metrics::timer::Timer;
use super::SessionTelemetry;

impl SessionTelemetry {
    fn record_metric(
        &self,
        tags: &[(&str, &str)],
        record: impl FnOnce(&MetricsClient, MetricTags<'_>) -> MetricsResult<()>,
    ) -> MetricsResult<()> {
        let Some(metrics) = &self.metrics else {
            return Ok(());
        };
        record(metrics, self.metric_tags(metrics, tags)?)
    }

    pub fn counter(&self, name: &str, inc: i64, tags: &[(&str, &str)]) {
        let res = self.record_metric(tags, |metrics, tags| {
            metrics.counter_with_tags(name, inc, tags)
        });

        if let Err(e) = res {
            tracing::warn!(target: super::LOG_TARGET, "metrics counter [{name}] failed: {e}");
        }
    }

    /// Record through the floating-point histogram; large integers may round.
    pub fn histogram(&self, name: &str, value: i64, tags: &[(&str, &str)]) {
        let res = self.record_metric(tags, |metrics, tags| {
            metrics.histogram_with_tags(name, value, tags)
        });

        if let Err(e) = res {
            tracing::warn!(target: super::LOG_TARGET, "metrics histogram [{name}] failed: {e}");
        }
    }

    pub fn record_duration(&self, name: &str, duration: Duration, tags: &[(&str, &str)]) {
        let res = self.record_metric(tags, |metrics, tags| {
            metrics.record_duration_with_tags(name, duration, tags)
        });

        if let Err(e) = res {
            tracing::warn!(target: super::LOG_TARGET, "metrics duration [{name}] failed: {e}");
        }
    }

    pub(super) fn record_count_and_duration(
        &self,
        count_name: &str,
        duration_name: &str,
        inc: i64,
        duration: Duration,
        tags: &[(&str, &str)],
    ) {
        let res = self.record_metric(tags, |metrics, tags| {
            metrics.record_count_and_duration_with_tags(count_name, duration_name, inc, duration, tags)
        });

        if let Err(e) = res {
            tracing::warn!(target: super::LOG_TARGET, "paired metrics [{count_name}, {duration_name}] failed: {e}");
        }
    }

    pub fn start_timer(&self, name: &str, tags: &[(&str, &str)]) -> Result<Timer, MetricsError> {
        let Some(metrics) = &self.metrics else {
            return Err(MetricsError::ExporterDisabled);
        };
        let tags = self.tags_with_metadata(tags)?;
        metrics.start_timer(name, &tags)
    }

    /// Drain this client's delta reader. With global metrics this is process-wide,
    /// not a per-session snapshot; only the interval owner should collect it.
    pub fn snapshot_metrics(&self) -> MetricsResult<ResourceMetrics> {
        let Some(metrics) = &self.metrics else {
            return Err(MetricsError::ExporterDisabled);
        };
        metrics.snapshot()
    }

    /// One collection interval in two views. The snapshot preserves metric
    /// names, scopes and attribute points (including lifecycle and e2e), while
    /// the compact observation sums intentionally discard those dimensions.
    /// Errors remain explicit instead of looking like a zero-activity interval.
    pub fn runtime_metrics_diagnostics(&self) -> MetricsResult<(RuntimeMetricsSummary, ResourceMetrics)> {
        let snapshot = self.snapshot_metrics()?;
        let summary = RuntimeMetricsSummary::from_snapshot(&snapshot);
        Ok((summary, snapshot))
    }

    fn metric_tags<'a>(
        &'a self,
        metrics: &MetricsClient,
        overrides: &'a [(&'a str, &'a str)],
    ) -> MetricsResult<MetricTags<'a>> {
        let base = if let Some(base) = self.metrics_base.get() {
            base
        } else {
            let base = metrics.prepare_attributes(&self.metadata_tag_refs()?)?;
            self.metrics_base.get_or_init(|| base)
        };
        Ok(MetricTags {
            base: Some(base.as_ref()),
            overrides,
        })
    }

    fn tags_with_metadata<'a>(
        &'a self,
        tags: &'a [(&'a str, &'a str)],
    ) -> MetricsResult<Vec<(&'a str, &'a str)>> {
        let mut merged = self.metadata_tag_refs()?;
        merged.extend(tags.iter().copied());
        Ok(merged)
    }

    fn metadata_tag_refs(&self) -> MetricsResult<Vec<(&str, &str)>> {
        SessionMetricTagValues {
            auth_mode: self.metadata.auth_mode.as_deref(),
            session_source: self.metadata.session_source.as_str(),
            originator: self.metadata.originator.as_str(),
            service_name: self.metadata.service_name.as_deref(),
            model: self.metadata.metrics_model.as_str(),
            app_version: self.metadata.app_version,
        }
        .into_tags()
    }
}
