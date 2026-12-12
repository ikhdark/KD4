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
use serde_json::Value;
use serde_json::json;

pub(super) const USAGE_ROUTE: &str = "usage";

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
        let url = self.route_url(USAGE_ROUTE)?;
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

/// Project the wire shape independently from usable quota observations. New fields or
/// a fractional percentage need not deserialize as the production client's integer model.
pub(super) fn project_rate_limit_capture(
    body: &str,
    pricing_chooser: bool,
) -> Result<Value, &'static str> {
    let payload: Value = serde_json::from_str(body).map_err(|_| "response_validation")?;
    let root = payload.as_object().ok_or("response_validation")?;
    let mut quotas = serde_json::Map::new();
    if let Some(plan) = root.get("plan_type").and_then(|value| {
        serde_json::from_value::<crate::types::PlanType>(value.clone()).ok()
    }) {
        quotas.insert("plan_type".into(), json!(plan));
    }
    if let Some(rate_limit) = root.get("rate_limit").and_then(project_quota_limit) {
        quotas.insert("rate_limit".into(), rate_limit);
    }
    if let Some(additional) = root.get("additional_rate_limits") {
        if let Some(limits) = additional.as_array() {
            // Preserve ordering and population; beyond this bound there are no row observations.
            quotas.insert(
                "additional_rate_limits".into(),
                json!({
                    "reported_rows": limits.len(),
                    "observed_rows": limits.iter().take(32).map(|limit| {
                        limit.get("rate_limit").and_then(project_quota_limit)
                    }).collect::<Vec<_>>(),
                }),
            );
        } else if additional.is_null() {
            quotas.insert("additional_rate_limits".into(), Value::Null);
        }
    }
    for (section, fields) in [
        ("credits", &["has_credits", "unlimited"][..]),
        ("spend_control", &["reached"][..]),
        ("rate_limit_reset_credits", &["available_count"][..]),
    ] {
        let Some(value) = root.get(section) else { continue };
        if value.is_null() {
            quotas.insert(section.into(), Value::Null);
        } else if let Some(detail) = value.as_object() {
            let retained = fields
                .iter()
                .filter_map(|&field| {
                    let value = detail.get(field)?;
                    (value.is_null() || match field {
                        "available_count" => value.as_i64().is_some(),
                        _ => value.is_boolean(),
                    })
                    .then_some((field.to_owned(), value.clone()))
                })
                .collect();
            quotas.insert(section.into(), Value::Object(retained));
        }
    }

    let mut remaining = 256;
    Ok(json!({
        "pricing_chooser": pricing_chooser,
        "quota_observations": quotas,
        "schema": usage_wire_shape(&payload, 0, &mut remaining),
    }))
}

fn project_quota_limit(value: &Value) -> Option<Value> {
    if value.is_null() {
        return Some(Value::Null);
    }
    let fields = value.as_object()?;
    let mut observed = serde_json::Map::new();
    for key in ["allowed", "limit_reached"] {
        if let Some(value) = fields.get(key).filter(|v| v.is_boolean() || v.is_null()) {
            observed.insert(key.into(), value.clone());
        }
    }
    for key in ["primary_window", "secondary_window"] {
        let Some(window) = fields.get(key) else { continue };
        if window.is_null() {
            observed.insert(key.into(), Value::Null);
        } else if let Some(window) = window.as_object() {
            let observation = ["used_percent", "limit_window_seconds", "reset_after_seconds", "reset_at"]
                .into_iter()
                .filter_map(|field| {
                    let value = window.get(field)?;
                    (value.is_null() || if field == "used_percent" {
                        value.is_number()
                    } else {
                        value.as_i64().is_some()
                    })
                    .then_some((field.to_owned(), value.clone()))
                })
                .collect();
            observed.insert(key.into(), Value::Object(observation));
        }
    }
    Some(Value::Object(observed))
}

/// Bounded schema-only discovery. Do not serialize scalar values or opaque map keys.
fn usage_wire_shape(value: &Value, depth: usize, remaining: &mut usize) -> Value {
    let kind = match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) => {
            let wire = n.as_str();
            if wire.contains(['e', 'E']) {
                "exponent_number"
            } else if wire.contains('.') {
                "decimal_number"
            } else {
                "integer"
            }
        }
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    };
    *remaining -= 1;
    match value {
        Value::Object(object) => {
            let mut fields = serde_json::Map::new();
            if depth < 5 {
                for (key, child) in object {
                    if *remaining == 0 || fields.len() == 32 {
                        break;
                    }
                    if safe_schema_field(key) {
                        fields.insert(key.clone(), usage_wire_shape(child, depth + 1, remaining));
                    }
                }
            }
            json!({"type": kind, "omitted_keys": object.len() - fields.len(), "fields": fields})
        }
        Value::Array(array) => {
            let mut elements = Vec::new();
            if depth < 5 {
                for child in array.iter().take(8) {
                    if *remaining == 0 {
                        break;
                    }
                    elements.push(usage_wire_shape(child, depth + 1, remaining));
                }
            }
            json!({"type": kind, "reported_rows": array.len(), "sample": elements})
        }
        _ => json!({"type": kind}),
    }
}

fn safe_schema_field(key: &str) -> bool {
    // Include these named fields as presence/type information, never as values.
    matches!(
        key,
        "account_id" | "user_id" | "organization_id" | "access_token" | "refresh_token"
    ) || (key.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && key.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && super::task_usage::safe_usage_label(key).is_some())
}

