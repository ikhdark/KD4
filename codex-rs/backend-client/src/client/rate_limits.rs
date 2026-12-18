//! Fetch account usage and map backend quotas to protocol snapshots.

use super::Client;
use crate::types::AdditionalRateLimitModel;
use crate::types::RateLimitReachedKind as BackendRateLimitReachedKind;
use crate::types::RateLimitStatusPayload;
use crate::types::RateLimitStatusWithResetCredits;
use crate::types::RateLimitsWithResetCredits;
use anyhow::Result;
use codex_protocol::account::PlanType as AccountPlanType;
use codex_protocol::protocol::CreditsSnapshot;
use codex_protocol::protocol::RateLimitReachedType;
use codex_protocol::protocol::RateLimitSnapshot;
use codex_protocol::protocol::RateLimitWindow;
use codex_protocol::protocol::SpendControlLimitSnapshot;
use http::Method;
use http::header::HeaderValue;

pub(super) const USAGE_ROUTE: &str = "usage";

impl Client {
    pub async fn get_rate_limits(&self) -> Result<RateLimitSnapshot> {
        let snapshots = self.get_rate_limits_many().await?;
        let preferred = snapshots
            .iter()
            .find(|snapshot| snapshot.limit_id.as_deref() == Some("codex"))
            .cloned();
        Ok(preferred.unwrap_or_else(|| snapshots[0].clone()))
    }

    pub async fn get_rate_limits_many(&self) -> Result<Vec<RateLimitSnapshot>> {
        Ok(self.get_rate_limits_with_reset_credits().await?.rate_limits)
    }

    pub async fn get_rate_limits_with_reset_credits(&self) -> Result<RateLimitsWithResetCredits> {
        self.get_rate_limits_for_usage(/*supports_luna_reserve*/ false)
            .await
    }

    /// Opt in only for clients that can apply Reserve, not for passive account usage readers.
    pub async fn get_rate_limits_with_luna_reserve(&self) -> Result<RateLimitsWithResetCredits> {
        self.get_rate_limits_for_usage(/*supports_luna_reserve*/ true)
            .await
    }

    async fn get_rate_limits_for_usage(
        &self,
        supports_luna_reserve: bool,
    ) -> Result<RateLimitsWithResetCredits> {
        let payload = self.get_rate_limit_status(supports_luna_reserve).await?;
        let ordinary_usage_allowed = payload
            .rate_limits
            .rate_limit
            .as_ref()
            .and_then(|limit| limit.as_deref())
            .map(|limit| limit.allowed);
        let mut rate_limits = Self::rate_limit_snapshots_from_payload(payload.rate_limits);
        let plan_type = rate_limits.first().and_then(|snapshot| snapshot.plan_type);
        let mut additional_rate_limit_models = Vec::new();
        for limit in payload.additional_rate_limits.into_iter().flatten() {
            if let Some(normal_model_slug) = limit.normal_model_slug {
                additional_rate_limit_models.push(AdditionalRateLimitModel {
                    rate_limit_index: rate_limits.len(),
                    normal_model_slug,
                });
            }
            rate_limits.push(Self::make_additional_rate_limit_snapshot(
                limit.details,
                plan_type,
            ));
        }
        Ok(RateLimitsWithResetCredits {
            rate_limits,
            additional_rate_limit_models,
            ordinary_usage_allowed,
            rate_limit_reset_credits: payload.rate_limit_reset_credits,
            account_id: payload.account_id,
            user_id: payload.user_id,
            rate_limit_upsell: payload.rate_limit_upsell,
        })
    }

    async fn get_rate_limit_status(
        &self,
        supports_luna_reserve: bool,
    ) -> Result<RateLimitStatusWithResetCredits> {
        let url = self.route_url(USAGE_ROUTE)?;
        let url = url.as_str();
        let mut req = self.request(Method::GET, url).headers(self.headers()?);
        if supports_luna_reserve {
            req = req.header("x-openai-codex-luna-reserve", HeaderValue::from_static("1"));
        }
        let (body, ct) = self.exec_request(req, "GET", url).await?;
        self.decode_json(url, &ct, &body)
    }

    // rate limit helpers
    fn rate_limit_snapshots_from_payload(
        payload: RateLimitStatusPayload,
    ) -> Vec<RateLimitSnapshot> {
        let plan_type = Some(Self::map_plan_type(payload.plan_type));
        let rate_limit_reached_type = payload
            .rate_limit_reached_type
            .flatten()
            .and_then(|details| Self::map_rate_limit_reached_type(details.kind));
        let mut snapshots = vec![Self::make_rate_limit_snapshot(
            Some("codex".to_string()),
            /*limit_name*/ None,
            payload.rate_limit.flatten().map(|details| *details),
            payload.credits.flatten().map(|details| *details),
            payload.spend_control.flatten().map(|details| *details),
            plan_type,
            rate_limit_reached_type,
        )];
        if let Some(additional) = payload.additional_rate_limits.flatten() {
            snapshots.extend(
                additional
                    .into_iter()
                    .map(|details| Self::make_additional_rate_limit_snapshot(details, plan_type)),
            );
        }
        snapshots
    }

    fn make_additional_rate_limit_snapshot(
        details: codex_backend_openapi_models::models::AdditionalRateLimitDetails,
        plan_type: Option<AccountPlanType>,
    ) -> RateLimitSnapshot {
        Self::make_rate_limit_snapshot(
            Some(details.metered_feature),
            Some(details.limit_name),
            details.rate_limit.flatten().map(|rate_limit| *rate_limit),
            /*credits*/ None,
            /*spend_control*/ None,
            plan_type,
            /*rate_limit_reached_type*/ None,
        )
    }

    fn make_rate_limit_snapshot(
        limit_id: Option<String>,
        limit_name: Option<String>,
        rate_limit: Option<crate::types::RateLimitStatusDetails>,
        credits: Option<crate::types::CreditStatusDetails>,
        spend_control: Option<codex_backend_openapi_models::models::SpendControlStatusDetails>,
        plan_type: Option<AccountPlanType>,
        rate_limit_reached_type: Option<RateLimitReachedType>,
    ) -> RateLimitSnapshot {
        let (primary, secondary) = match rate_limit {
            Some(details) => (
                Self::map_rate_limit_window(details.primary_window),
                Self::map_rate_limit_window(details.secondary_window),
            ),
            None => (None, None),
        };
        let spend_control_reached = spend_control.as_ref().map(|details| details.reached);
        let individual_limit = spend_control
            .and_then(|details| details.individual_limit.flatten())
            .map(|details| Self::map_individual_limit(*details));
        RateLimitSnapshot {
            limit_id,
            limit_name,
            primary,
            secondary,
            credits: Self::map_credits(credits),
            individual_limit,
            spend_control_reached,
            plan_type,
            rate_limit_reached_type,
        }
    }

    fn map_rate_limit_reached_type(
        kind: BackendRateLimitReachedKind,
    ) -> Option<RateLimitReachedType> {
        match kind {
            BackendRateLimitReachedKind::RateLimitReached => {
                Some(RateLimitReachedType::RateLimitReached)
            }
            BackendRateLimitReachedKind::WorkspaceOwnerCreditsDepleted => {
                Some(RateLimitReachedType::WorkspaceOwnerCreditsDepleted)
            }
            BackendRateLimitReachedKind::WorkspaceMemberCreditsDepleted => {
                Some(RateLimitReachedType::WorkspaceMemberCreditsDepleted)
            }
            BackendRateLimitReachedKind::WorkspaceOwnerUsageLimitReached => {
                Some(RateLimitReachedType::WorkspaceOwnerUsageLimitReached)
            }
            BackendRateLimitReachedKind::WorkspaceMemberUsageLimitReached => {
                Some(RateLimitReachedType::WorkspaceMemberUsageLimitReached)
            }
            BackendRateLimitReachedKind::Unknown => None,
        }
    }

    fn map_rate_limit_window(
        window: Option<Option<Box<crate::types::RateLimitWindowSnapshot>>>,
    ) -> Option<RateLimitWindow> {
        let snapshot = window.flatten().map(|details| *details)?;

        let used_percent = f64::from(snapshot.used_percent);
        let window_minutes = Self::window_minutes_from_seconds(snapshot.limit_window_seconds);
        let resets_at = Some(snapshot.reset_at);
        Some(RateLimitWindow {
            used_percent,
            window_minutes,
            resets_at,
        })
    }

    fn map_credits(credits: Option<crate::types::CreditStatusDetails>) -> Option<CreditsSnapshot> {
        let details = credits?;

        Some(CreditsSnapshot {
            has_credits: details.has_credits,
            unlimited: details.unlimited,
            balance: details.balance.flatten(),
        })
    }

    fn map_individual_limit(
        details: crate::types::SpendControlLimitDetails,
    ) -> SpendControlLimitSnapshot {
        SpendControlLimitSnapshot {
            limit: details.limit,
            used: details.used,
            remaining_percent: details.remaining_percent,
            resets_at: details.reset_at,
        }
    }

    fn map_plan_type(plan_type: crate::types::PlanType) -> AccountPlanType {
        match plan_type {
            crate::types::PlanType::Free => AccountPlanType::Free,
            crate::types::PlanType::Go => AccountPlanType::Go,
            crate::types::PlanType::Plus => AccountPlanType::Plus,
            crate::types::PlanType::Pro => AccountPlanType::Pro,
            crate::types::PlanType::ProMax => AccountPlanType::ProMax,
            crate::types::PlanType::ProLite => AccountPlanType::ProLite,
            crate::types::PlanType::Team => AccountPlanType::Team,
            crate::types::PlanType::SelfServeBusinessProLite => {
                AccountPlanType::SelfServeBusinessProLite
            }
            crate::types::PlanType::SelfServeBusinessUsageBased => {
                AccountPlanType::SelfServeBusinessUsageBased
            }
            crate::types::PlanType::Business => AccountPlanType::Business,
            crate::types::PlanType::Ent26 => AccountPlanType::Ent26,
            crate::types::PlanType::EnterpriseCbpAutomation => {
                AccountPlanType::EnterpriseCbpAutomation
            }
            crate::types::PlanType::EnterpriseCbpUsageBased => {
                AccountPlanType::EnterpriseCbpUsageBased
            }
            crate::types::PlanType::Enterprise => AccountPlanType::Enterprise,
            crate::types::PlanType::Edu | crate::types::PlanType::Education => AccountPlanType::Edu,
            // The fork's account protocol does not yet expose these upstream tiers.
            crate::types::PlanType::EduPlus | crate::types::PlanType::EduPro => {
                AccountPlanType::Unknown
            }
            crate::types::PlanType::Guest
            | crate::types::PlanType::FreeWorkspace
            | crate::types::PlanType::Quorum
            | crate::types::PlanType::K12
            | crate::types::PlanType::Unknown => AccountPlanType::Unknown,
        }
    }

    fn window_minutes_from_seconds(seconds: i32) -> Option<i64> {
        if seconds <= 0 {
            return None;
        }

        let seconds_i64 = i64::from(seconds);
        Some((seconds_i64 + 59) / 60)
    }
}
