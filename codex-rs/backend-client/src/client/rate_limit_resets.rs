//! Backend client operations for reading available rate-limit reset credits and consuming one.

use super::Client;
use crate::types::AdditionalRateLimitModel;
use crate::types::ConsumeRateLimitResetCreditResponse;
use crate::types::RateLimitResetCreditsDetails;
use crate::types::RateLimitStatusWithResetCredits;
use crate::types::RateLimitsWithResetCredits;
use anyhow::Result;
use http::Method;
use http::header::CONTENT_TYPE;
use http::header::HeaderValue;
use serde::Serialize;

#[derive(Serialize)]
struct ConsumeRateLimitResetCreditRequest<'a> {
    redeem_request_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    credit_id: Option<&'a str>,
}

impl Client {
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
        let url = self.route_url("usage")?;
        let url = url.as_str();
        let mut req = self.request(Method::GET, url).headers(self.headers()?);
        if supports_luna_reserve {
            req = req.header("x-openai-codex-luna-reserve", HeaderValue::from_static("1"));
        }
        let (body, ct) = self.exec_request(req, "GET", url).await?;
        self.decode_json(url, &ct, &body)
    }

    pub async fn list_rate_limit_reset_credits(&self) -> Result<RateLimitResetCreditsDetails> {
        let url = self.route_url("rate-limit-reset-credits")?;
        let url = url.as_str();
        let req = self.request(Method::GET, url).headers(self.headers()?);
        let (body, ct) = self.exec_request(req, "GET", url).await?;
        self.decode_json(url, &ct, &body)
    }

    pub async fn consume_rate_limit_reset_credit(
        &self,
        redeem_request_id: &str,
    ) -> Result<ConsumeRateLimitResetCreditResponse> {
        self.consume_rate_limit_reset_credit_request(redeem_request_id, /*credit_id*/ None)
            .await
    }

    pub async fn consume_rate_limit_reset_credit_by_id(
        &self,
        redeem_request_id: &str,
        credit_id: &str,
    ) -> Result<ConsumeRateLimitResetCreditResponse> {
        self.consume_rate_limit_reset_credit_request(redeem_request_id, Some(credit_id))
            .await
    }

    async fn consume_rate_limit_reset_credit_request(
        &self,
        redeem_request_id: &str,
        credit_id: Option<&str>,
    ) -> Result<ConsumeRateLimitResetCreditResponse> {
        let url = self.route_url("rate-limit-reset-credits/consume")?;
        let url = url.as_str();
        let req = self
            .request(Method::POST, url)
            .headers(self.headers()?)
            .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
            .json(&ConsumeRateLimitResetCreditRequest {
                redeem_request_id,
                credit_id,
            });
        let (body, ct) = self.exec_request(req, "POST", url).await?;
        self.decode_json(url, &ct, &body)
    }
}

