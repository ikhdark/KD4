//! Owns which service tier a request may use.

use codex_features::Feature;

use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use codex_protocol::config_types::SERVICE_TIER_DEFAULT_REQUEST_VALUE;
use codex_protocol::config_types::ServiceTier;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::SessionId;
use crate::session::*;

pub(crate) async fn service_tier_for_sampling(
    sess: &Session,
    turn: &TurnContext,
) -> Option<String> {
    // Settings bursts may settle while planning or tools are running. Collapse
    // them at the request boundary instead of pinning every request to the
    // transient value captured when the turn was constructed.
    let configured_service_tier = sess.configured_service_tier().await;
    sess.maybe_emit_service_tier_warning(turn, configured_service_tier.as_deref())
        .await;
    crate::session::get_service_tier(
        configured_service_tier,
        turn.config.features.enabled(Feature::FastMode),
        &turn.model_info,
    )
}

enum TierOmission {
    FastModeDisabled,
    Unsupported,
}

fn service_tier_omission(
    tier: &str,
    fast_mode_enabled: bool,
    model_info: &ModelInfo,
) -> Option<TierOmission> {
    // Keep explicit Standard even with FastMode disabled. Keep Flex until
    // request preflight validates it rather than silently changing its route.
    if tier == SERVICE_TIER_DEFAULT_REQUEST_VALUE || tier == ServiceTier::Flex.request_value() {
        None
    } else if !fast_mode_enabled {
        Some(TierOmission::FastModeDisabled)
    } else if !model_info.supports_service_tier(tier) {
        Some(TierOmission::Unsupported)
    } else {
        None
    }
}

pub(crate) fn get_service_tier(
    configured_service_tier: Option<String>,
    fast_mode_enabled: bool,
    model_info: &ModelInfo,
) -> Option<String> {
    configured_service_tier
        .filter(|tier| service_tier_omission(tier, fast_mode_enabled, model_info).is_none())
}

pub(super) fn unsupported_service_tier_warning(
    configured_service_tier: Option<&str>,
    fast_mode_enabled: bool,
    model_info: &ModelInfo,
) -> Option<String> {
    let service_tier = configured_service_tier?;
    Some(match service_tier_omission(service_tier, fast_mode_enabled, model_info)? {
        TierOmission::FastModeDisabled => format!(
            "Configured service tier `{service_tier}` will be omitted from requests because FastMode is disabled (`features.fast_mode = false`)."
        ),
        TierOmission::Unsupported => format!(
            "Configured service tier `{service_tier}` is not advertised as supported for model `{}` and will be omitted from requests.",
            model_info.slug
        ),
    })
}

impl Session {
    /// The current preference, including accepted updates after turn creation.
    /// Workers always read the tree's root preference at each request boundary.
    /// A tier saved on a worker, including a pin from an older build, is ignored.
    pub(crate) async fn configured_service_tier(&self) -> Option<String> {
        if let Some(root) = self.root_service_tier_for_worker() {
            return root;
        }
        self.state
            .lock()
            .await
            .session_configuration
            .service_tier
            .clone()
    }

    /// The root's current preference, or `None` when this session is the root.
    pub(super) fn root_service_tier_for_worker(&self) -> Option<Option<String>> {
        (self.session_id() != SessionId::from(self.thread_id))
            .then(|| self.services.agent_control.root_service_tier())
    }
}

impl Session {
    pub(crate) async fn maybe_emit_service_tier_warning(
        &self,
        tc: &TurnContext,
        configured_service_tier: Option<&str>,
    ) {
        let warning = unsupported_service_tier_warning(
            configured_service_tier,
            tc.config.features.enabled(Feature::FastMode),
            &tc.model_info,
        );
        {
            let mut previous = tc
                .service_tier_warning
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *previous == warning {
                return;
            }
            *previous = warning.clone();
        }
        // Never hold the deduplication lock while publishing or persisting.
        if let Some(message) = warning {
            self.send_event(tc, EventMsg::Warning(WarningEvent { message }))
                .await;
        }
    }
}
