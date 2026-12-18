//! Shared project-discovery reuse telemetry for instruction and Git lookup.
use codex_otel::MetricsClient;

const PROJECT_DISCOVERY_REUSE_METRIC: &str = "codex.project_discovery_reuse";

pub(crate) fn record_project_discovery_reuse(
    metrics: Option<&MetricsClient>,
    consumer: &'static str,
    result: &'static str,
    reason: &'static str,
) -> codex_otel::Result<()> {
    let Some(metrics) = metrics else {
        return Ok(());
    };
    metrics.counter(
        PROJECT_DISCOVERY_REUSE_METRIC,
        /*inc*/ 1,
        &[
            ("consumer", consumer),
            ("result", result),
            ("reason", reason),
        ],
    )
}
