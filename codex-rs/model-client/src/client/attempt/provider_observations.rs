//! Owns what the provider reported during one attempt.

use codex_api::ProviderPhase;

#[derive(Debug, Default, Clone, serde::Serialize)]
pub(super) struct ProviderPhaseReceipt {
    pub(super) first_us: u64,
    pub(super) last_us: u64,
    pub(super) count: u64,
}

/// Bounded control-event receipts before API-to-core delivery; never server phase durations.
#[derive(Debug, Default, Clone, serde::Serialize)]
pub(super) struct ProviderObservations {
    pub(super) version: u32,
    pub(super) response_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) response_service_tier: Option<String>,
    /// The accepted completion's own evidence, not an earlier phase or the request.
    /// Null means that completion did not report a tier. Check the conflict flags
    /// before using a reported value; omission means no usable completion evidence.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) completed_response_service_tier: Option<Option<String>>,
    pub(super) response_service_tier_invalid: bool,
    // Fixed-size per-attempt phase history; overflow isn't complete coverage.
    pub(super) service_tier_observations: Vec<ProviderTierObservation>,
    pub(super) service_tier_observations_dropped: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) prompt_cache_diagnostics: Option<serde_json::Value>,
    pub(super) prompt_cache_diagnostics_invalid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) reasoning_input: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) billing: Option<serde_json::Value>,
    /// First server-reported timing report for this attempt (`responsesapi.websocket_timing`).
    /// Present only when the provider sent one (runtime metrics requested); never client-derived.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) server_timing: Option<serde_json::Value>,
    pub(super) server_timing_events: u64,
    pub(super) server_timing_invalid: bool,
    pub(super) created_at: Option<f64>,
    pub(super) completed_at: Option<f64>,
    pub(super) invalid: bool,
    pub(super) safety_buffering_events: u64,
    pub(super) first_safety_buffering_us: Option<u64>,
    pub(super) phases: std::collections::BTreeMap<&'static str, ProviderPhaseReceipt>,
    /// Summed arrival spans of paired provider reasoning items (`output_item.added` to
    /// `output_item.done`), for any number of strictly alternating items. Observed at the
    /// client like `phases`; never derived from reasoning tokens. An unpaired or
    /// overlapping boundary sets `reasoning_item_spans_invalid` instead of guessing.
    pub(super) reasoning_item_span_us: u64,
    pub(super) reasoning_item_spans_paired: u64,
    pub(super) reasoning_item_spans_invalid: bool,
    #[serde(skip)]
    pub(super) reasoning_item_open_us: Option<u64>,
}

impl ProviderObservations {
    pub(super) fn record_service_tier(
        &mut self,
        phase: ProviderPhase,
        observation: &mut codex_api::ProviderObservation,
        now_us: u64,
    ) {
        let phase = match phase {
            ProviderPhase::ScopedOutputTokens => ProviderPhase::InProgress,
            phase => phase,
        };
        let id = observation.response_id.as_deref();
        let invalid = observation.response_service_tier_invalid
            || observation.invalid_source_fields
            || now_us == u64::MAX
            || id.is_none()
            || self.response_id.as_deref().is_some_and(|previous| Some(previous) != id);
        let tier = observation.response_service_tier.take();
        if phase == ProviderPhase::Completed && !invalid {
            self.completed_response_service_tier = Some(tier.clone());
        }
        if tier.is_none() && !observation.response_service_tier_invalid {
            return;
        }

        self.response_service_tier_invalid |= invalid
            || self.service_tier_observations.iter().any(|previous| {
                previous.service_tier.as_deref().zip(tier.as_deref())
                    .is_some_and(|(earlier, current)| {
                        earlier != current
                            && (previous.phase == phase
                                || (earlier != "auto" && current != "auto"))
                    })
            });
        if !self.response_service_tier_invalid
            && let Some(tier) = tier.as_ref()
            && (phase == ProviderPhase::Completed || self.response_service_tier.is_none())
        {
            self.response_service_tier = Some(tier.clone());
        }
        if self.service_tier_observations.len() < 16 {
            self.service_tier_observations.push(ProviderTierObservation {
                phase,
                at_us: now_us,
                response_id: observation.response_id.clone(),
                service_tier: tier,
                invalid,
            });
        } else {
            // Dropped detail precludes a qualified completed tier; it
            // does not turn a consistent raw label into a conflict.
            self.service_tier_observations_dropped =
                self.service_tier_observations_dropped.saturating_add(1);
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub(super) struct ProviderTierObservation {
    phase: ProviderPhase,
    at_us: u64,
    response_id: Option<String>,
    service_tier: Option<String>,
    invalid: bool,
}

#[derive(Debug, Clone, Copy, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RequestServiceTierStatus {
    Present,
    Omitted,
    Redacted,
}
