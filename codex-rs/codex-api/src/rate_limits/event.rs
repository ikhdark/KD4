//! Owns rate limits decoded from a stream event.

use codex_protocol::account::PlanType;
use codex_protocol::protocol::CreditsSnapshot;
use codex_protocol::protocol::RateLimitSnapshot;
use codex_protocol::protocol::RateLimitWindow;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::normalize_limit_id;

#[derive(Debug, Deserialize)]
struct RateLimitEventWindow {
    #[serde(deserialize_with = "deserialize_used_percent")]
    used_percent: f64,
    window_minutes: Option<i64>,
    reset_at: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct RateLimitEventDetails {
    primary: Option<Value>,
    secondary: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct RateLimitEventCredits {
    has_credits: bool,
    unlimited: bool,
    balance: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct RateLimitEventBody {
    plan_type: Option<Value>,
    rate_limits: Option<Value>,
    credits: Option<Value>,
    #[serde(default, deserialize_with = "deserialize_present_value")]
    metered_limit_name: Option<Value>,
    #[serde(default, deserialize_with = "deserialize_present_value")]
    limit_name: Option<Value>,
}

pub(crate) fn rate_limit_snapshot_from_event(
    event: RateLimitEventBody,
) -> Option<RateLimitSnapshot> {
    let plan_type: Option<PlanType> = parse_event_field(event.plan_type);
    let details: Option<RateLimitEventDetails> = parse_event_field(event.rate_limits);
    let credits: Option<RateLimitEventCredits> = parse_event_field(event.credits);
    let explicit_identity = event.metered_limit_name.is_some() || event.limit_name.is_some();
    let metered_limit_name: Option<String> = parse_event_field(event.metered_limit_name);
    let limit_name: Option<String> = parse_event_field(event.limit_name);
    let (mut primary, mut secondary) = if let Some(details) = details {
        (
            map_event_window(parse_event_field(details.primary)),
            map_event_window(parse_event_field(details.secondary)),
        )
    } else {
        (None, None)
    };
    let limit_id = [metered_limit_name.as_deref(), limit_name.as_deref()]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|name| !name.is_empty())
        .map(normalize_limit_id);

    let unusable_identity = explicit_identity && limit_id.is_none();
    if unusable_identity {
        // Preserve usable account-level data, not a window for an unknown bucket.
        primary = None;
        secondary = None;
    }

    // Only an actual unnamed window identifies the `codex` bucket. Account
    // observations do not select a bucket, and empty frames are not updates.
    let limit_id = limit_id.or_else(|| {
        (primary.is_some() || secondary.is_some()).then(|| "codex".to_string())
    });
    if limit_id.is_none() && credits.is_none() && plan_type.is_none() {
        return None;
    }

    let credits = credits.map(|credits| CreditsSnapshot {
        has_credits: credits.has_credits,
        unlimited: credits.unlimited,
        balance: credits.balance,
    });
    Some(RateLimitSnapshot {
        limit_id,
        limit_name: None,
        primary,
        secondary,
        credits,
        individual_limit: None,
        spend_control_reached: None,
        plan_type,
        rate_limit_reached_type: None,
    })
}

fn deserialize_present_value<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

fn parse_event_field<T: DeserializeOwned>(value: Option<Value>) -> Option<T> {
    serde_json::from_value(value?).ok()
}

fn deserialize_used_percent<'de, D: serde::Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    let value = f64::deserialize(d)?;
    if (0.0..=100.0).contains(&value) {
        Ok(value)
    } else {
        Err(serde::de::Error::custom("rate limit percentage must be between 0 and 100"))
    }
}

fn map_event_window(window: Option<RateLimitEventWindow>) -> Option<RateLimitWindow> {
    let window = window?;
    Some(RateLimitWindow {
        used_percent: window.used_percent,
        window_minutes: window.window_minutes,
        resets_at: window.reset_at,
    })
}
