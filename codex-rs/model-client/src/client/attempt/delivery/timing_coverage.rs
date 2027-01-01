//! Provenance of the timing evidence retained for one physical attempt.

use super::ModelStreamDelivery;
use serde::Serialize;

#[derive(Default, Serialize)]
#[serde(rename_all = "snake_case")]
enum TimingSource {
    ProviderReported,
    ClientObserved,
    Estimated,
    #[default]
    Unavailable,
}

/// Source is independent of completeness: partial arrivals are observations,
/// not a claim about the unobserved remainder or engine execution.
#[derive(Default, Serialize)]
pub(super) struct TimingCoverage {
    server_timing: TimingSource,
    provider_created_at: TimingSource,
    provider_completed_at: TimingSource,
    phase_receipts: TimingSource,
    socket_arrivals: TimingSource,
    relay_chunks: TimingSource,
    output_token_arrivals: TimingSource,
    cross_process_alignment: TimingSource,
}

impl TimingCoverage {
    pub(super) fn from_delivery(delivery: &ModelStreamDelivery, qualified_tokens: bool) -> Self {
        use TimingSource::*;
        let mut coverage = Self::default();
        if let Some(provider) = &delivery.provider_observations {
            if !provider.phases.is_empty() {
                coverage.phase_receipts = ClientObserved;
            }
            if !provider.invalid {
                if provider.created_at.is_some() {
                    coverage.provider_created_at = ProviderReported;
                }
                if provider.completed_at.is_some() {
                    coverage.provider_completed_at = ProviderReported;
                }
                // A report can cover a whole logical turn. Its presence does
                // not imply per-attempt prefill or decode duration coverage.
                if !provider.server_timing_invalid && provider.server_timing.is_some() {
                    coverage.server_timing = ProviderReported;
                }
            }
        }
        if delivery.ingress_process_us.as_ref().is_some_and(|ingress| ingress.has_arrivals()) {
            coverage.socket_arrivals = ClientObserved;
        }
        if delivery.first_output_chunk_us.is_some() && !delivery.saturated {
            coverage.relay_chunks = ClientObserved;
        }
        if qualified_tokens {
            coverage.output_token_arrivals = ClientObserved;
        }
        if delivery.attempt_start_process_us.is_some()
            && delivery.dispatch_ready_us.is_some()
            && delivery.dispatch_ready_unix_us.is_some()
        {
            coverage.cross_process_alignment = Estimated;
        }
        coverage
    }
}
