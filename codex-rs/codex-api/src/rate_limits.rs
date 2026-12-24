use codex_protocol::account::PlanType;
use codex_protocol::protocol::CreditsSnapshot;
use codex_protocol::protocol::RateLimitReachedType;
use codex_protocol::protocol::RateLimitSnapshot;
use codex_protocol::protocol::RateLimitWindow;
use http::HeaderMap;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::BTreeSet;
use std::fmt::Display;

#[derive(Debug)]
pub struct RateLimitError {
    pub message: String,
}

impl Display for RateLimitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

/// Parses the default Codex rate-limit header family into a `RateLimitSnapshot`.
pub fn parse_default_rate_limit(headers: &HeaderMap) -> Option<RateLimitSnapshot> {
    parse_rate_limit_for_limit(headers, /*limit_id*/ None)
}

/// Parses all known rate-limit header families into update records keyed by limit id.
pub fn parse_all_rate_limits(headers: &HeaderMap) -> Vec<RateLimitSnapshot> {
    let mut snapshots = Vec::new();
    if let Some(snapshot) = parse_default_rate_limit(headers)
        && has_rate_limit_data(&snapshot)
    {
        snapshots.push(snapshot);
    }

    let mut limit_ids: BTreeSet<String> = BTreeSet::new();

    for name in headers.keys() {
        let header_name = name.as_str().to_ascii_lowercase();
        if let Some(limit_id) = header_name_to_limit_id(&header_name)
            && limit_id != "codex"
        {
            limit_ids.insert(limit_id);
        }
    }

    snapshots.extend(limit_ids.into_iter().filter_map(|limit_id| {
        // The default snapshot already carries the account observation.
        let snapshot = parse_limit_headers(headers, Some(limit_id.as_str()), None);
        has_rate_limit_data(&snapshot).then_some(snapshot)
    }));

    snapshots
}

/// Parses rate-limit headers for the provided limit id.
///
/// `limit_id` should match the server-provided metered limit id (e.g. `codex`,
/// `codex_other`). When omitted, this defaults to the legacy `codex` header family.
pub fn parse_rate_limit_for_limit(
    headers: &HeaderMap,
    limit_id: Option<&str>,
) -> Option<RateLimitSnapshot> {
    let mut snapshot = parse_limit_headers(headers, limit_id, parse_credits_snapshot(headers));
    if limit_id.is_none_or(|id| id.trim().is_empty())
        && snapshot.limit_name.is_none()
        && snapshot.primary.is_none()
        && snapshot.secondary.is_none()
    {
        snapshot.credits.as_ref()?;
        snapshot.limit_id = None;
    }
    Some(snapshot)
}

fn parse_limit_headers(
    headers: &HeaderMap,
    limit_id: Option<&str>,
    credits: Option<CreditsSnapshot>,
) -> RateLimitSnapshot {
    let normalized_limit = limit_id
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("codex")
        .to_ascii_lowercase()
        .replace('_', "-");
    let prefix = format!("x-{normalized_limit}");
    let primary = parse_rate_limit_window(
        headers,
        &format!("{prefix}-primary-used-percent"),
        &format!("{prefix}-primary-window-minutes"),
        &format!("{prefix}-primary-reset-at"),
    );

    let secondary = parse_rate_limit_window(
        headers,
        &format!("{prefix}-secondary-used-percent"),
        &format!("{prefix}-secondary-window-minutes"),
        &format!("{prefix}-secondary-reset-at"),
    );

    let normalized_limit_id = normalize_limit_id(&normalized_limit);
    let limit_name_header = format!("{prefix}-limit-name");
    let parsed_limit_name = parse_header_str(headers, &limit_name_header)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(std::string::ToString::to_string);

    RateLimitSnapshot {
        limit_id: Some(normalized_limit_id),
        limit_name: parsed_limit_name,
        primary,
        secondary,
        credits,
        individual_limit: None,
        spend_control_reached: None,
        plan_type: None,
        rate_limit_reached_type: None,
    }
}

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

    // Only an actual unnamed window identifies the legacy bucket. Account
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

/// Parses the bespoke Codex rate-limit headers into a `RateLimitSnapshot`.
pub fn parse_promo_message(headers: &HeaderMap) -> Option<String> {
    parse_header_str(headers, "x-codex-promo-message")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(std::string::ToString::to_string)
}

pub(crate) fn parse_rate_limit_reached_type(headers: &HeaderMap) -> Option<RateLimitReachedType> {
    parse_header_str(headers, "x-codex-rate-limit-reached-type")?
        .trim()
        .parse()
        .ok()
}

fn parse_rate_limit_window(
    headers: &HeaderMap,
    used_percent_header: &str,
    window_minutes_header: &str,
    resets_at_header: &str,
) -> Option<RateLimitWindow> {
    let used_percent: Option<f64> = parse_header_f64(headers, used_percent_header);

    used_percent.map(|used_percent| {
        let window_minutes = parse_header_i64(headers, window_minutes_header);
        let resets_at = parse_header_i64(headers, resets_at_header);

        RateLimitWindow {
            used_percent,
            window_minutes,
            resets_at,
        }
    })
}

fn parse_credits_snapshot(headers: &HeaderMap) -> Option<CreditsSnapshot> {
    let has_credits = parse_header_bool(headers, "x-codex-credits-has-credits")?;
    let unlimited = parse_header_bool(headers, "x-codex-credits-unlimited")?;
    let balance = parse_header_str(headers, "x-codex-credits-balance")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(std::string::ToString::to_string);
    Some(CreditsSnapshot {
        has_credits,
        unlimited,
        balance,
    })
}

fn parse_header_f64(headers: &HeaderMap, name: &str) -> Option<f64> {
    parse_header_str(headers, name)?
        .parse::<f64>()
        .ok()
        .filter(|v| (0.0..=100.0).contains(v))
}

fn parse_header_i64(headers: &HeaderMap, name: &str) -> Option<i64> {
    parse_header_str(headers, name)?.parse::<i64>().ok()
}

fn parse_header_bool(headers: &HeaderMap, name: &str) -> Option<bool> {
    let raw = parse_header_str(headers, name)?;
    if raw.eq_ignore_ascii_case("true") || raw == "1" {
        Some(true)
    } else if raw.eq_ignore_ascii_case("false") || raw == "0" {
        Some(false)
    } else {
        None
    }
}

fn parse_header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok()
}

fn has_rate_limit_data(snapshot: &RateLimitSnapshot) -> bool {
    snapshot.primary.is_some() || snapshot.secondary.is_some() || snapshot.credits.is_some()
}

fn header_name_to_limit_id(header_name: &str) -> Option<String> {
    let prefix = header_name
        .strip_suffix("-primary-used-percent")
        .or_else(|| header_name.strip_suffix("-secondary-used-percent"))?;
    let limit = prefix.strip_prefix("x-")?;
    Some(normalize_limit_id(limit))
}

fn normalize_limit_id(name: &str) -> String {
    name.trim().to_ascii_lowercase().replace('-', "_")
}

