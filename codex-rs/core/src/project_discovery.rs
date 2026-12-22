//! Shared project-discovery reuse telemetry for instruction and Git lookup.
use codex_otel::MetricsClient;

const PROJECT_DISCOVERY_REUSE_METRIC: &str = "codex.project_discovery_reuse";

pub(crate) enum DiscoveryConsumer {
    AgentsMd,
    Git,
}

pub(crate) enum DiscoveryOutcome {
    Matched,
    ContextUnavailable,
    CwdMismatch,
    MarkersMismatch,
    BoundaryChanged,
    CheckoutRootUnavailable,
    NearerMarkerOrUnavailable,
    GitMarkerUnavailable,
    GitMarkerInvalid,
}

impl DiscoveryConsumer {
    pub(crate) fn record(self, metrics: Option<&MetricsClient>, outcome: DiscoveryOutcome) {
        let Some(metrics) = metrics else { return };
        let consumer = match self {
            Self::AgentsMd => "agents_md",
            Self::Git => "git",
        };
        let (result, reason) = match outcome {
            DiscoveryOutcome::Matched => ("hit", "matched"),
            DiscoveryOutcome::ContextUnavailable => ("miss", "context_unavailable"),
            DiscoveryOutcome::CwdMismatch => ("miss", "cwd_mismatch"),
            DiscoveryOutcome::MarkersMismatch => ("miss", "markers_mismatch"),
            DiscoveryOutcome::BoundaryChanged => ("miss", "boundary_changed"),
            DiscoveryOutcome::CheckoutRootUnavailable => ("miss", "checkout_root_unavailable"),
            DiscoveryOutcome::NearerMarkerOrUnavailable => ("miss", "nearer_marker_or_unavailable"),
            DiscoveryOutcome::GitMarkerUnavailable => ("miss", "git_marker_unavailable"),
            DiscoveryOutcome::GitMarkerInvalid => ("miss", "git_marker_invalid"),
        };
        if let Err(err) = metrics.counter(
            PROJECT_DISCOVERY_REUSE_METRIC,
            1,
            &[("consumer", consumer), ("result", result), ("reason", reason)],
        ) {
            tracing::warn!("project discovery reuse metric failed: {err}");
        }
    }
}
