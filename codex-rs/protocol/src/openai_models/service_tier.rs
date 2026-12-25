//! Decides which service tier a model request may use.

use crate::config_types::SERVICE_TIER_DEFAULT_REQUEST_VALUE;
use crate::config_types::ServiceTier;
use super::ModelInfo;
use super::ModelServiceTier;

pub const SPEED_TIER_FAST: &str = "fast";

fn supports_service_tier(
    service_tiers: &[ModelServiceTier],
    additional_speed_tiers: &[String],
    service_tier: &str,
) -> bool {
    // Legacy Fast metadata remains additive when a catalog also supplies modern tiers.
    service_tiers.iter().any(|tier| tier.id == service_tier)
        || (service_tier == ServiceTier::Fast.request_value()
            && additional_speed_tiers
                .iter()
                .any(|tier| tier == SPEED_TIER_FAST))
}

impl ModelInfo {
    /// Standard is a routing preference; named tiers require catalog support.
    pub fn accepts_configured_service_tier(&self, service_tier: &str) -> bool {
        service_tier == SERVICE_TIER_DEFAULT_REQUEST_VALUE || self.supports_service_tier(service_tier)
    }

    pub fn validate_explicit_flex(&self, service_tier: Option<&str>) -> Result<(), String> {
        if service_tier != Some(ServiceTier::Flex.request_value())
            || self.supports_service_tier(ServiceTier::Flex.request_value())
        {
            return Ok(());
        }
        let alternatives = std::iter::once(SERVICE_TIER_DEFAULT_REQUEST_VALUE)
            .chain(self.service_tiers.iter().map(|tier| tier.id.as_str()))
            .collect::<Vec<_>>()
            .join(", ");
        Err(format!(
            "Flex routing is not advertised for model `{}`. Choose one of: {alternatives}.",
            self.slug
        ))
    }

    pub fn supports_service_tier(&self, service_tier: &str) -> bool {
        supports_service_tier(
            &self.service_tiers,
            &self.additional_speed_tiers,
            service_tier,
        )
    }

    pub fn service_tier_for_request(&self, service_tier: Option<String>) -> Option<String> {
        service_tier.filter(|service_tier| {
            if self.accepts_configured_service_tier(service_tier) {
                return true;
            }
            // Session callers surface a user-facing warning before filtering.
            // Keep the final transport guard observable for other callers too.
            tracing::warn!(
                target: super::LOG_TARGET, model = %self.slug,
                service_tier = %service_tier,
                "omitting service tier not advertised as supported by the request model"
            );
            false
        })
    }
}
